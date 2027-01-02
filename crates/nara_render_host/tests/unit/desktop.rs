use nara_core::Mat3;
use nara_ecs::Entity;
use nara_window::{WindowPlugin, WindowResolution};

use nara_render_core::{
    ExtractedView, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderPlugin, RenderTarget, RenderTargetDependency, RenderViewId, ViewDimension, ViewLoadOp,
    ViewMapping2d, ViewportRect, WorldCanvas, view::AdditionalViews,
};

use super::device::desktop_pipeline_cache_config;
use super::draw::{capture_desktop_frame, propagate_image_redraws};
use super::presentation::publish_ime;
use super::*;

#[path = "desktop/mobile.rs"]
mod mobile;

#[cfg(feature = "timestamp-support")]
#[test]
fn present_pacing_reports_successive_primary_intervals_across_reporting_windows() {
    let mut world = World::new();
    world.insert_resource(PrimaryWindowId::default());
    let mut pacing = PresentPacing::default();
    let mut now = Instant::now();
    let mode = wgpu::PresentMode::Fifo;
    pacing.present(&world, WindowId::PRIMARY, 1, mode, now);
    assert!(pacing.report().contains("windowed_present_p50_ms=n/a"));
    for ms in 1..=20 {
        now += Duration::from_millis(ms);
        pacing.present(&world, WindowId::PRIMARY, 1, mode, now);
    }
    let report = pacing.report();
    assert!(report.contains("windowed_present_p50_ms=10.500 windowed_present_p95_ms=19.000"));
    assert!(report.contains("Fifo, n=20"));
    now += Duration::from_millis(7);
    pacing.present(&world, WindowId::PRIMARY, 1, mode, now);
    assert!(pacing.report().contains("windowed_present_p95_ms=7.000"));
    world.insert_resource(PrimaryWindowId(WindowId::new(2)));
    pacing.present(&world, WindowId::new(2), 1, mode, now);
    assert!(pacing.intervals.is_empty());
    pacing.present(
        &world,
        WindowId::new(2),
        1,
        wgpu::PresentMode::Immediate,
        now,
    );
    assert!(pacing.intervals.is_empty());
}

#[cfg(feature = "timestamp-support")]
#[test]
fn present_pacing_excludes_primary_downtime_while_secondary_keeps_presenting() {
    let mut world = World::new();
    world.insert_resource(PrimaryWindowId::default());
    let handles = BackendWindowHandles::default();
    let start = Instant::now();
    let mut driver = DesktopPresentationDriver {
        stats: Some(PresentationStats {
            start,
            presents: 0,
            pacing: PresentPacing::default(),
        }),
        ..Default::default()
    };
    let primary = WindowId::PRIMARY;
    let secondary = WindowId::new(2);
    let present = |driver: &mut DesktopPresentationDriver, world: &World, id, generation, ms| {
        driver.stats.as_mut().unwrap().pacing.present(
            world,
            id,
            generation,
            wgpu::PresentMode::Fifo,
            start + Duration::from_millis(ms),
        );
    };
    present(&mut driver, &world, primary, 1, 0);
    driver.clear_display(&mut world, &handles, secondary);
    present(&mut driver, &world, primary, 1, 16);
    assert_eq!(
        driver.stats.as_ref().unwrap().pacing.intervals,
        [Duration::from_millis(16)]
    );
    driver.clear_display(&mut world, &handles, primary);
    present(&mut driver, &world, secondary, 1, 2000);
    assert!(driver.stats.as_ref().unwrap().pacing.last.is_none());
    present(&mut driver, &world, primary, 1, 3000);
    present(&mut driver, &world, secondary, 1, 3005);
    present(&mut driver, &world, primary, 1, 3012);
    assert_eq!(
        driver.stats.as_ref().unwrap().pacing.intervals,
        [Duration::from_millis(12)]
    );
    // A complete detach and rebind can also happen between maintenance calls.
    present(&mut driver, &world, primary, 2, 8000);
    present(&mut driver, &world, primary, 2, 8018);
    assert_eq!(
        driver.stats.as_ref().unwrap().pacing.intervals,
        [Duration::from_millis(18)]
    );
    driver.publication.epoch = Some(DeviceLifecycle::default().begin_request().unwrap());
    driver
        .publication
        .submitted
        .insert(RenderTarget::Window(primary));
    driver.detach_display(&mut world, &handles);
    assert!(driver.publication.epoch.is_none());
    assert!(driver.publication.submitted.is_empty());
    present(&mut driver, &world, primary, 2, 13000);
    assert!(
        driver
            .stats
            .as_mut()
            .unwrap()
            .pacing
            .report()
            .contains("windowed_present_p95_ms=n/a")
    );
}

#[test]
fn a1_fake_windows_skip_non_ready_surfaces_and_reject_stale_geometry() {
    use crate::surface::{acquisition_boundary, configuration_boundary};
    use nara_ecs::bevy_ecs::system::SystemState;
    use nara_render_core::{WorldPointer, gpu::GpuCallbackHub};
    use nara_window::{WindowImeRect, WindowImeState, backend::WindowHandleProvider};
    use std::sync::atomic::AtomicBool;

    let handles = BackendWindowHandles::default();
    let extent = WindowResolution::new(1152, 768);
    let first = WindowId::PRIMARY;
    let sibling = WindowId::new(2);
    for id in [first, sibling] {
        handles
            .insert_with_resolution(id, WindowHandleProvider::new(Arc::new(FakeNative)), extent)
            .unwrap();
    }
    let (first_owner, first_lease) = handles.acquire_surface(first).unwrap().into_parts();
    let (_sibling_owner, sibling_lease) = handles.acquire_surface(sibling).unwrap().into_parts();
    let epoch = DeviceLifecycle::default().begin_request().unwrap();
    let hub = GpuCallbackHub::new(epoch);
    let signal = Arc::new(AtomicBool::new(false));
    let mut calls = BTreeMap::<WindowId, (usize, usize)>::new();
    let mut configured = BTreeMap::new();
    let mut submit = |leases: [&nara_window::backend::WindowSurfaceLease; 2], frame_index| {
        let mut stamps = Vec::new();
        for lease in leases {
            let Some((current, boundary)) = configuration_boundary(&hub, lease).unwrap() else {
                continue;
            };
            assert!(matches!(hub.owner(), Err(WgpuRenderError::GpuBoundaryBusy)));
            if configured.insert(current.stamp.window, current.stamp) != Some(current.stamp) {
                calls.entry(current.stamp.window).or_default().0 += 1;
            }
            drop(boundary);
        }
        let mut images = Vec::new();
        for lease in leases {
            let Some((current, boundary)) = acquisition_boundary(&hub, lease).unwrap() else {
                continue;
            };
            calls.entry(current.stamp.window).or_default().1 += 1;
            images.push(boundary.track_surface_image());
            stamps.push(WindowPresentationStamp {
                surface: current.stamp,
                gpu_epoch: epoch.nonzero(),
                frame_index,
                presentation_sequence: frame_index,
                external_texture_revision: Some(frame_index),
            });
        }
        if !images.is_empty() {
            let owner = hub.owner().unwrap();
            assert!(matches!(
                owner.require_no_surface_images(),
                Err(WgpuRenderError::GpuBoundaryBusy)
            ));
            owner.check_live().unwrap();
        }
        drop(images);
        stamps
    };
    let before = submit([&first_lease, &sibling_lease], 1)[0];
    assert!(publish_mock(&first_lease, before, &signal));
    let original_gen = before.surface.geometry;

    handles
        .update_geometry(first, WindowResolution::new(0, 0))
        .unwrap();
    assert_eq!(
        handles.surface_lifecycle(first).unwrap().state,
        WindowSurfaceState::ZeroExtent
    );
    assert_eq!(
        submit([&first_lease, &sibling_lease], 2)[0].surface.window,
        sibling
    );
    handles.update_geometry(first, extent).unwrap();
    handles.set_occluded(first, true);
    assert_eq!(
        handles.surface_lifecycle(first).unwrap().state,
        WindowSurfaceState::Occluded
    );
    assert_eq!(
        submit([&first_lease, &sibling_lease], 3)[0].surface.window,
        sibling
    );
    handles.set_occluded(first, false);
    handles.set_surface_available(first, false);
    assert_eq!(
        handles.surface_lifecycle(first).unwrap().state,
        WindowSurfaceState::SurfaceDetached
    );
    assert_eq!(
        submit([&first_lease, &sibling_lease], 4)[0].surface.window,
        sibling
    );
    handles.set_surface_available(first, true);
    assert!(!handles.can_attach_surface(first));
    drop(first_owner);
    first_lease.confirm_owner_dropped().unwrap();
    let (_first_owner, first_lease) = handles.acquire_surface(first).unwrap().into_parts();

    let before_resize = handles
        .surface_lifecycle(first)
        .unwrap()
        .stamp
        .geometry
        .get();
    for resolution in [
        WindowResolution::new(960, 640),
        extent,
        extent.with_scale_factor(1.5),
    ] {
        handles.update_geometry(first, resolution).unwrap();
    }
    let after = submit([&first_lease, &sibling_lease], 5)[0];
    assert!(after.surface.geometry > original_gen);
    assert_eq!(after.surface.geometry.get(), before_resize + 3);
    assert!(after.surface.binding > before.surface.binding);
    assert!(publish_mock(&first_lease, after, &signal));
    assert!(!publish_mock(&first_lease, before, &signal));

    let mut runtime = desktop_runtime(None, true);
    runtime.drive(Duration::ZERO).unwrap();
    let runtime_generation = runtime.generation();
    let mut picking = None;
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut query = world.query::<(nara_ecs::Entity, &mut Window)>();
                let (entity, mut window) = query.single_mut(world).unwrap();
                window.resolution = extent.with_scale_factor(1.5);
                let frame = capture_desktop_frame(
                    world,
                    runtime_generation,
                    5,
                    [world.get::<Window>(entity).unwrap()],
                    None,
                )
                .unwrap()
                .unwrap();
                let packet = &frame.packets()[0];
                publish_managed_world_frame(
                    world,
                    packet,
                    Some(WorldInputMapping2d::identity()),
                    &handles,
                    after,
                );
                publish_managed_world_frame(world, packet, None, &handles, before);
                let rect = WindowImeRect::new([12.0, 24.0], [1.0, 16.0]);
                world.entity_mut(entity).insert(WindowImeState {
                    enabled: true,
                    candidate_rect: Some(rect),
                });
                publish_ime(world, &handles, after);
                world.entity_mut(entity).insert(WindowImeState::default());
                publish_ime(world, &handles, before);
                assert_eq!(
                    world
                        .get::<PresentedWindowIme>(entity)
                        .unwrap()
                        .intent
                        .candidate_rect,
                    Some(rect)
                );
                let mut query = SystemState::<WorldPointer>::new(world);
                picking = query.get(world).unwrap().frame_index(first);
            })
        })
        .unwrap();
    assert_eq!(picking, Some(5));

    handles.request_retirement(first).unwrap();
    assert_eq!(
        handles.surface_lifecycle(first).unwrap().state,
        WindowSurfaceState::Closing
    );
    assert_eq!(
        submit([&first_lease, &sibling_lease], 6)[0].surface.window,
        sibling
    );
    assert_eq!(calls[&first], (2, 2));
    assert_eq!(calls[&sibling], (1, 6));
}

fn desktop_runtime(world_canvas: Option<WorldCanvas>, camera: bool) -> RuntimeInstance {
    let mut app = App::new();
    app.add_plugins((
        WindowPlugin {
            primary_window: Some(Window::new(
                "Desktop test",
                WindowResolution::new(1152, 768),
            )),
        },
        RenderPlugin { world_canvas },
        DesktopPresentationPlugin,
    ))
    .unwrap();
    if camera {
        let extent = world_canvas.map_or(Extent2d::new(1152, 768).unwrap(), WorldCanvas::extent);
        publish_view(
            app.world_mut().unwrap(),
            RenderTarget::PrimaryWindow,
            extent,
        );
    }
    RuntimeInstance::start(app).unwrap()
}

fn publish_view(world: &mut World, target: RenderTarget, extent: Extent2d) {
    let mut contributions = world.resource_mut::<AdditionalViews>();
    let mut frame = contributions.views(ViewDimension::TwoD).unwrap().to_vec();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    frame.push(ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Load,
    });
    contributions
        .capture(ViewDimension::TwoD, |views| {
            *views = frame;
            Ok::<_, std::convert::Infallible>(())
        })
        .unwrap();
}

#[test]
fn capture_keeps_world_canvas_and_surface_at_distinct_extents() {
    let canvas = WorldCanvas::new(320, 180).unwrap();
    let mut runtime = desktop_runtime(Some(canvas), true);
    runtime.drive(Duration::from_millis(16)).unwrap();
    let world = runtime.world();
    let window = world
        .iter_entities()
        .find_map(|entity| entity.get::<Window>())
        .unwrap();
    let frame = capture_desktop_frame(world, runtime.generation(), 1, [window], None)
        .unwrap()
        .unwrap();
    let [packet] = frame.packets() else {
        panic!("expected one window")
    };

    assert!(matches!(packet.target(), RenderFrameTarget::Window(target) if target.id == window.id));
    assert_eq!(packet.target().extent(), Extent2d::new(1152, 768).unwrap());
    assert_eq!(packet.world_canvas().unwrap().extent(), canvas.extent());
    assert_eq!(packet.views()[0].viewport.extent(), canvas.extent());
}

#[test]
fn camera_free_capture_uses_window_space_for_any_overlay() {
    struct Overlay;
    impl nara_render_core::gpu::RenderPass for Overlay {
        fn execute(
            &mut self,
            _: &mut nara_render_core::gpu::RenderPassContext<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }
    let mut runtime = desktop_runtime(None, false);
    runtime.drive(Duration::from_millis(16)).unwrap();
    let world = runtime.world();
    let window = world
        .iter_entities()
        .find_map(|entity| entity.get::<Window>())
        .unwrap();
    assert!(
        capture_desktop_frame(world, runtime.generation(), 1, [window], None)
            .unwrap()
            .is_none()
    );
    let mut passes = RenderPassRegistry::default();
    passes
        .register_overlay(nara_render_core::graph::PassId("test.overlay"), Overlay)
        .unwrap();
    let frame = capture_desktop_frame(world, runtime.generation(), 1, [window], Some(&passes))
        .unwrap()
        .unwrap();
    let [packet] = frame.packets() else {
        panic!("expected one window")
    };
    assert!(packet.views().is_empty());
    assert_eq!(packet.target().extent(), Extent2d::new(1152, 768).unwrap());
}

#[test]
fn desktop_capture_orders_registered_image_before_its_window_consumer() {
    let mut runtime = desktop_runtime(None, true);
    let image = RenderImage2d::allocate_handle().unwrap();
    let extent = Extent2d::new(48, 32).unwrap();
    let image_packet = RenderImagePacket::new(image, extent).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut targets = world.resource_mut::<RenderImageTargets>();
                targets.insert(image_packet);
                targets.add_dependency(RenderTargetDependency {
                    producer: image,
                    consumer: RenderTarget::PrimaryWindow,
                });
                publish_view(world, RenderTarget::Image(image), extent);
            })
        })
        .unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let resized =
                    RenderImagePacket::new(image, Extent2d::new(24, 16).unwrap()).unwrap();
                world.resource_mut::<RenderImageTargets>().insert(resized);
            })
        })
        .unwrap();
    let world = runtime.world();
    let window = world
        .iter_entities()
        .find_map(|entity| entity.get::<Window>())
        .unwrap();
    let frame = capture_desktop_frame(world, runtime.generation(), 1, [window], None)
        .unwrap()
        .unwrap();
    let [producer, consumer] = frame.packets() else {
        panic!("expected image and window")
    };
    assert_eq!(producer.target(), RenderFrameTarget::Image(image_packet));
    assert_eq!(producer.views()[0].viewport.extent(), extent);
    assert_eq!(consumer.image_inputs(), &[image]);
}

#[test]
fn maintenance_without_a_native_surface_cannot_publish_a_frame() {
    let mut runtime = desktop_runtime(None, true);
    let mut driver = DesktopPresentationDriver::default();
    let handles = BackendWindowHandles::default();
    runtime.drive(Duration::from_millis(16)).unwrap();

    let now = Instant::now();
    assert_eq!(
        driver.maintain(&mut runtime, &handles, now).unwrap(),
        Default::default()
    );
    assert_eq!(
        runtime.world().resource::<DesktopPresentation>().latest(),
        None
    );
    assert!(
        driver
            .retire(&mut runtime, &handles, &[WindowId::PRIMARY], now)
            .unwrap()
    );
}

#[test]
fn gpu_occlusion_retries_and_recovers_without_a_platform_callback() {
    use crate::surface::transient_occlusion;
    use nara_window::backend::WindowHandleProvider;
    use std::sync::atomic::AtomicBool;

    struct FakeWindow;
    impl wgpu::rwh::HasWindowHandle for FakeWindow {
        fn window_handle(&self) -> Result<wgpu::rwh::WindowHandle<'_>, wgpu::rwh::HandleError> {
            Err(wgpu::rwh::HandleError::NotSupported)
        }
    }
    impl wgpu::rwh::HasDisplayHandle for FakeWindow {
        fn display_handle(&self) -> Result<wgpu::rwh::DisplayHandle<'_>, wgpu::rwh::HandleError> {
            Err(wgpu::rwh::HandleError::NotSupported)
        }
    }

    let now = Instant::now();
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert_with_resolution(
            id,
            WindowHandleProvider::new(Arc::new(FakeWindow)),
            WindowResolution::new(64, 64),
        )
        .unwrap();
    let (_owner, lease) = handles.acquire_surface(id).unwrap().into_parts();
    let stamp = lease.ready().unwrap().stamp;
    let presentation = WindowPresentationStamp {
        surface: stamp,
        gpu_epoch: DeviceLifecycle::default()
            .begin_request()
            .unwrap()
            .nonzero(),
        frame_index: 1,
        presentation_sequence: 1,
        external_texture_revision: None,
    };
    let available = Arc::new(AtomicBool::new(false));
    assert!(publish_mock(&lease, presentation, &available));
    assert!(matches!(
        transient_occlusion(&lease),
        SurfaceAcquisition::Occluded
    ));
    assert_eq!(handles.current_presentation(id), None);
    assert_eq!(lease.ready().unwrap().stamp, stamp);

    let mut slot = SurfaceSlot {
        retry: SurfaceRetry::after_attempt(stamp, now),
        ..Default::default()
    };
    let deadline = now + SURFACE_RETRY_INTERVAL;
    assert!(!slot.take_attempt(stamp, true, true, now));
    assert!(!slot.take_attempt(stamp, true, false, deadline - Duration::from_millis(1)));
    // A healthy Poll window and a pending RTT continue to produce work before the retry.
    let sibling = WindowSurfaceStamp {
        window: WindowId::new(2),
        ..stamp
    };
    let mut healthy = SurfaceSlot::default();
    for offset in 0..SURFACE_RETRY_INTERVAL.as_millis() as u64 {
        let tick = now + Duration::from_millis(offset);
        assert!(healthy.take_attempt(sibling, true, true, tick));
        assert!(!slot.take_attempt(stamp, true, true, tick));
    }
    assert!(healthy.take_attempt(sibling, true, true, deadline));
    assert!(slot.take_attempt(stamp, true, false, deadline));
    assert!(publish_mock(
        &lease,
        WindowPresentationStamp {
            presentation_sequence: 2,
            ..presentation
        },
        &available
    ));
    assert!(!slot.take_attempt(stamp, true, false, deadline));

    slot.retry = SurfaceRetry::after_attempt(stamp, now);
    handles
        .update_geometry(id, WindowResolution::new(96, 64))
        .unwrap();
    let resized = lease.ready().unwrap().stamp;
    assert!(!slot.take_attempt(resized, false, false, deadline));
    assert!(slot.retry.is_none());
    assert!(slot.take_attempt(resized, true, true, deadline));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn a_lost_device_retires_its_epoch_without_closing_the_runtime() {
    let mut runtime = desktop_runtime(None, true);
    let context = crate::test_support::gpu::isolated_gpu(None, Default::default());
    context.device().destroy();
    let mut driver = DesktopPresentationDriver {
        renderer: Some(Renderer::new(context)),
        ..Default::default()
    };
    let handles = BackendWindowHandles::default();
    let now = Instant::now();

    let mut progress = driver.maintain(&mut runtime, &handles, now).unwrap();
    let timeout = Instant::now() + Duration::from_secs(5);
    while runtime.world().resource::<Lifecycle>().gpu().phase == Phase::WaitingForRetirement {
        assert_eq!(progress.next_wake, None);
        assert!(Instant::now() < timeout);
        progress = driver.maintain(&mut runtime, &handles, now).unwrap();
    }
    assert_eq!(progress.next_wake, Some(now + Duration::from_millis(100)));
    assert_eq!(
        runtime.world().resource::<Lifecycle>().gpu().phase,
        Phase::Backoff
    );
    assert_eq!(runtime.state(), RuntimeState::Running);
    assert!(driver.renderer.is_none());
    assert_eq!(driver.device.state(), DeviceLifecycleState::Starting);
    let deadline = now + Duration::from_secs(5);
    while !driver
        .retire(&mut runtime, &handles, &[WindowId::PRIMARY], Instant::now())
        .unwrap()
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(driver.renderer.is_none());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn duplicate_late_registration_preserves_the_active_desktop_registry() {
    use nara_render_core::{
        gpu::{RenderPass, RenderPassContext},
        graph::PassId,
    };

    struct Overlay;
    impl RenderPass for Overlay {
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let context = crate::test_support::gpu::shared_gpu(None);
    let mut renderer = Renderer::new(context);
    let id = PassId("test.original");
    renderer.passes_mut().register_overlay(id, Overlay).unwrap();
    let mut driver = DesktopPresentationDriver {
        renderer: Some(renderer),
        ..Default::default()
    };
    let mut pending = RenderPassRegistry::default();
    pending.register_overlay(id, Overlay).unwrap();
    let mut world = World::new();
    world.insert_non_send(pending);
    driver.adopt_late_passes(&mut world);
    // A retry sees no pending registrations because the first attempt rejected the batch.
    driver.adopt_late_passes(&mut world);
    let error = driver
        .pending_registration_error
        .as_ref()
        .map(|(message, _)| message.as_str())
        .unwrap();
    assert!(error.contains(id.0));
    assert_eq!(
        world.resource::<DesktopPresentation>().last_error(),
        Some(error)
    );
    assert!(world.get_non_send::<RenderPassRegistry>().is_none());
    assert!(
        driver
            .renderer
            .as_ref()
            .unwrap()
            .passes()
            .overlay_ids()
            .eq([id])
    );
}

#[cfg(all(feature = "render-diagnostics", not(target_family = "wasm")))]
#[test]
fn suspend_and_retire_withdraw_readings_and_keep_recovery_history() {
    let mut runtime = desktop_runtime(None, true);
    let mut driver = DesktopPresentationDriver::default();
    let handles = BackendWindowHandles::default();
    let now = Instant::now();
    for epoch in 1..=3 {
        driver.transition.history.install(epoch, now);
        driver.transition.history.lose(epoch, now);
    }
    for suspend in [true, false] {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.insert_resource(DesktopGpuHealth {
                        frames_in_flight: 2,
                        frame_limit: 3,
                        drs_scale: Some(0.75),
                        ..Default::default()
                    });
                    crate::recovery::publish_health(
                        world,
                        Some(nara_render_core::gpu::RenderMemoryPressure(
                            nara_core::MemoryPressureLevel::Elevated,
                        )),
                    );
                    assert_eq!(
                        world
                            .resource::<RenderDiagnostics>()
                            .health()
                            .unwrap()
                            .drs_scale_bps
                            .value(),
                        Some(&7500)
                    );
                })
            })
            .unwrap();
        if suspend {
            driver.suspend(&mut runtime, &handles, now).unwrap();
        } else {
            driver.retire(&mut runtime, &handles, &[], now).unwrap();
        }
        let world = runtime.world();
        let h = world.resource::<RenderDiagnostics>().health().unwrap();
        assert_eq!(h.gpu_breaker.value().unwrap().to_string(), "Open");
        assert_eq!(h.device_losses.value(), Some(&3));
        assert_eq!(h.drs_scale_bps, Default::default());
        assert_eq!(h.frames_in_flight, Default::default());
        assert_eq!(h.gpu_pressure, Default::default());
        assert!(!world.contains_resource::<DesktopGpuHealth>());
        #[cfg(feature = "dev-runtime")]
        assert_eq!(
            h,
            &world.resource::<nara_dev_runtime::ObservedEngineHealth>().0
        );
    }
}

#[test]
fn wait_redraw_propagates_from_an_image_through_consumers_only() {
    let image = || {
        RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(16, 16).unwrap(),
        )
        .unwrap()
    };
    let (source, intermediate) = (image(), image());
    let (first, sibling) = (WindowId::PRIMARY, WindowId::new(2));
    let window = |id| Window {
        id,
        resolution: WindowResolution::new(16, 16),
        ..Default::default()
    };
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_window(&window(first), true);
    builder.add_window(&window(sibling), true);
    let mut targets = RenderImageTargets::default();
    targets.insert(source);
    targets.insert(intermediate);
    targets.add_dependency(RenderTargetDependency {
        producer: source.image(),
        consumer: RenderTarget::Image(intermediate.image()),
    });
    targets.add_dependency(RenderTargetDependency {
        producer: intermediate.image(),
        consumer: RenderTarget::Window(first),
    });
    builder.add_image_targets(&targets);
    let frame = builder.build().unwrap();
    let mut changed = HashSet::from([RenderTarget::Image(source.image())]);
    propagate_image_redraws(frame.packets(), &mut changed);
    assert_eq!(
        changed,
        HashSet::from([
            RenderTarget::Image(source.image()),
            RenderTarget::Image(intermediate.image()),
            RenderTarget::Window(first),
        ])
    );
    assert!(!changed.contains(&RenderTarget::Window(sibling)));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "timestamp-support")]
fn render_stats_enables_desktop_pass_timing() {
    use nara_render_core::{
        RenderFrameSourceGeneration, build_image_render_frame_packet,
        gpu::{GpuProfilerConfig, RenderInput},
    };
    if !nara_render_core::gpu::render_stats_enabled() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--nocapture",
                "render_stats_enables_desktop_pass_timing",
            ])
            .env("NARA_RENDER_STATS", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            result.status.success()
                && stderr.contains("[nara] GPU:")
                && stderr.contains("presents/s"),
            "{stderr}"
        );
        return;
    }
    let mut driver = DesktopPresentationDriver::default();
    let mut world = World::new();
    world.init_resource::<Lifecycle>();
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    assert!(driver.ensure_renderer(&mut world, instance, None).unwrap());
    assert!(world.resource::<GpuProfilerConfig>().pass_profiling);
    let renderer = driver.renderer.as_mut().unwrap();
    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(nara_core::Color::WHITE),
    });
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let (_, report) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    crate::test_support::gpu::wait_for_submission(
        renderer.context(),
        &report.ticket,
        Duration::from_secs(5),
    );
    renderer.poll_gpu().unwrap();
    if renderer
        .context()
        .adapter()
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY)
    {
        assert!(
            !renderer
                .latest_gpu_pass_timings()
                .unwrap()
                .passes
                .is_empty()
        );
    }
    let stats = driver.stats.as_mut().unwrap();
    stats.start -= Duration::from_secs(1);
    stats.record(renderer, 1);
    assert_eq!(stats.presents, 0);
}

struct FakeNative;

impl wgpu::rwh::HasWindowHandle for FakeNative {
    fn window_handle(&self) -> Result<wgpu::rwh::WindowHandle<'_>, wgpu::rwh::HandleError> {
        Err(wgpu::rwh::HandleError::NotSupported)
    }
}

impl wgpu::rwh::HasDisplayHandle for FakeNative {
    fn display_handle(&self) -> Result<wgpu::rwh::DisplayHandle<'_>, wgpu::rwh::HandleError> {
        Err(wgpu::rwh::HandleError::NotSupported)
    }
}

#[test]
fn resumed_surface_retries_only_the_replaced_window_on_the_same_frame() {
    use nara_window::backend::WindowHandleProvider;
    let provider = || WindowHandleProvider::new(Arc::new(FakeNative));
    let id = WindowId::PRIMARY;
    let sibling = WindowId::new(42);
    let handles = BackendWindowHandles::default();
    let mut world = World::new();
    let mut driver = DesktopPresentationDriver {
        last_frame: Some(12),
        ..Default::default()
    };
    for window in [id, sibling] {
        handles.insert(window, provider()).unwrap();
        driver.surfaces.insert(window, SurfaceSlot::default());
    }
    let (_other, sibling_lease) = handles.acquire_surface(sibling).unwrap().into_parts();
    let (old, stale) = handles.acquire_surface(id).unwrap().into_parts();
    let before = stale.ready().unwrap().stamp;
    driver.surfaces.get_mut(&id).unwrap().retry =
        SurfaceRetry::after_attempt(before, Instant::now());
    handles.detach_surface(id).unwrap();
    handles
        .reattach_surface(id, provider(), WindowResolution::default())
        .unwrap();
    assert!(
        driver
            .sync_surfaces(&mut world, &handles)
            .unwrap()
            .is_empty()
    );
    assert!(driver.surfaces[&id].retry.is_none());
    drop(old);
    let targets = driver.sync_surfaces(&mut world, &handles).unwrap();
    assert_eq!(targets, HashSet::from([RenderTarget::Window(id)]));
    assert!(
        driver
            .sync_surfaces(&mut world, &handles)
            .unwrap()
            .is_empty()
    );
    assert_eq!(driver.last_frame, Some(12));
    let (_owner, lease) = handles.acquire_surface(id).unwrap().into_parts();
    assert!(lease.ready().unwrap().stamp.binding > before.binding);
    assert!(sibling_lease.can_acquire_frame());
    assert!(!stale.can_acquire_frame());
}

#[test]
fn gpu_busy_retry_wakes_immediately_without_disturbing_surface_retries() {
    use nara_window::backend::WindowHandleProvider;

    let handles = BackendWindowHandles::default();
    let busy_window = WindowId::PRIMARY;
    let surface_window = WindowId::new(2);
    for id in [busy_window, surface_window] {
        handles
            .insert(id, WindowHandleProvider::new(Arc::new(FakeNative)))
            .unwrap();
    }
    let busy_stamp = handles.surface_lifecycle(busy_window).unwrap().stamp;
    let surface_stamp = handles.surface_lifecycle(surface_window).unwrap().stamp;
    let now = Instant::now();
    let busy_retry = SurfaceRetry::after_gpu_busy(busy_stamp, now).unwrap();
    let surface_retry = SurfaceRetry::after_attempt(surface_stamp, now).unwrap();
    assert!(busy_retry.at < surface_retry.at);

    let mut driver = DesktopPresentationDriver::default();
    driver.surfaces.insert(
        busy_window,
        SurfaceSlot {
            retry: Some(busy_retry),
            ..Default::default()
        },
    );
    driver.surfaces.insert(
        surface_window,
        SurfaceSlot {
            retry: Some(surface_retry),
            ..Default::default()
        },
    );
    let busy_image = RenderImage2d::allocate_handle().unwrap();
    let surface_image = RenderImage2d::allocate_handle().unwrap();
    let extent = Extent2d::new(4, 4).unwrap();
    driver.image_retries.insert(
        busy_image,
        ImageRetry {
            packet: RenderImagePacket::new(busy_image, extent).unwrap(),
            registration: None,
            kind: RetryKind::GpuBusy,
            at: now + GPU_POLL_INTERVAL,
        },
    );
    driver.image_retries.insert(
        surface_image,
        ImageRetry {
            packet: RenderImagePacket::new(surface_image, extent).unwrap(),
            registration: None,
            kind: RetryKind::Surface,
            at: now + SURFACE_RETRY_INTERVAL,
        },
    );

    let mut redraws = HashSet::new();
    driver.wake_gpu_busy_retries(&mut redraws);
    assert!(driver.surfaces[&busy_window].retry.is_none());
    assert!(driver.surfaces[&surface_window].retry.is_some());
    assert!(!driver.image_retries.contains_key(&busy_image));
    assert!(driver.image_retries.contains_key(&surface_image));
    assert!(redraws.contains(&RenderTarget::Window(busy_window)));
    assert!(redraws.contains(&RenderTarget::Image(busy_image)));
    assert!(!redraws.contains(&RenderTarget::Window(surface_window)));
    assert!(!redraws.contains(&RenderTarget::Image(surface_image)));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn render_desktop_frame_preflight_targets_busy_skips_surface_acquire() {
    use nara_render_core::{
        RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, WorldCanvas,
        build_image_render_frame_packet,
        gpu::{RenderInput, RenderMemoryBudget},
    };

    let extent = Extent2d::new(16, 16).unwrap();
    let mut runtime = desktop_runtime(WorldCanvas::new(extent.width, extent.height), true);
    runtime.drive(Duration::ZERO).unwrap();
    let generation = runtime.generation();
    let mut renderer = Renderer::new(crate::test_support::gpu::isolated_gpu(
        None,
        Default::default(),
    ));
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(nara_core::Color::WHITE),
    });
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let (_held, _) = renderer
        .render_to_image(&World::new(), &RenderInput::capture(&World::new(), packet))
        .unwrap();
    let mut acquire_called = false;
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.insert_resource(RenderMemoryBudget {
                    max_active_textures: Some(1),
                    ..Default::default()
                });
                let window = world.query::<&Window>().single(world).unwrap();
                let window_extent = Extent2d::new(
                    window.resolution.physical_width,
                    window.resolution.physical_height,
                )
                .unwrap();
                let frame = capture_desktop_frame(world, generation, 1, [window], None)
                    .unwrap()
                    .unwrap();
                let submission = renderer
                    .render_desktop_frame(
                        world,
                        &frame,
                        &[(
                            WindowId::PRIMARY,
                            window_extent,
                            wgpu::TextureFormat::Bgra8UnormSrgb,
                        )],
                        &HashSet::new(),
                        None,
                        |_owner, _needed| {
                            acquire_called = true;
                            Ok::<Vec<(_, _, crate::SurfaceFrame<'_>)>, AppRunError>(Vec::new())
                        },
                    )
                    .unwrap();
                assert!(matches!(
                    submission.output,
                    Some(Err(WgpuRenderError::TargetsBusy))
                ));
                assert!(submission.acquired.is_empty());
            });
        })
        .unwrap();
    assert!(
        !acquire_called,
        "desktop preflight TargetsBusy must not acquire a swapchain texture"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn render_desktop_frame_prewarm_slice_skips_acquire_and_aborts_frame() {
    use std::{cell::Cell, rc::Rc};

    use nara_render_core::{
        ViewPipelineId, WorldCanvas,
        gpu::{
            PrewarmBudget, RenderPassContext, RenderViewPass, ViewGraph, ViewPassResources,
            ViewStepId,
        },
    };

    struct StubPrewarmPass {
        steps: Rc<Cell<usize>>,
        aborts: Rc<Cell<usize>>,
        reply: Option<nara_render_core::gpu::PsoPrewarmReport>,
    }

    impl RenderViewPass for StubPrewarmPass {
        fn abort_frame(&mut self) {
            self.aborts.set(self.aborts.get() + 1);
        }

        fn plan(
            &self,
            _graph: &mut ViewGraph<'_>,
            _view: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }

        fn has_startup_prewarm(&self) -> bool {
            true
        }

        fn step_startup_prewarm(
            &mut self,
            _gpu: &GpuContext,
            _budget: Option<usize>,
        ) -> Result<Option<nara_render_core::gpu::PsoPrewarmReport>, WgpuRenderError> {
            self.steps.set(self.steps.get() + 1);
            Ok(self.reply)
        }

        fn record(
            &mut self,
            _context: &mut RenderPassContext<'_>,
            _view: &ExtractedView,
            _step: ViewStepId,
            _pass: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let extent = Extent2d::new(16, 16).unwrap();
    let mut runtime = desktop_runtime(WorldCanvas::new(extent.width, extent.height), true);
    runtime.drive(Duration::ZERO).unwrap();
    let generation = runtime.generation();
    let mut renderer = Renderer::new(crate::test_support::gpu::isolated_gpu(
        None,
        Default::default(),
    ));
    let steps = Rc::new(Cell::new(0));
    let aborts = Rc::new(Cell::new(0));
    renderer
        .passes_mut()
        .register_view_pass(
            ViewPipelineId::RENDER_3D,
            StubPrewarmPass {
                steps: Rc::clone(&steps),
                aborts: Rc::clone(&aborts),
                reply: Some(nara_render_core::gpu::PsoPrewarmReport {
                    planned: 3,
                    resident: 1,
                    compiled: 1,
                    pending: 2,
                    blocking: 2,
                    queued: 2,
                    ..Default::default()
                }),
            },
        )
        .unwrap();
    let mut acquire_called = false;
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let window = world.query::<&Window>().single(world).unwrap();
                let window_extent = Extent2d::new(
                    window.resolution.physical_width,
                    window.resolution.physical_height,
                )
                .unwrap();
                let frame = capture_desktop_frame(world, generation, 1, [window], None)
                    .unwrap()
                    .unwrap();
                let mut expired = || false;
                let submission = renderer
                    .render_desktop_frame(
                        world,
                        &frame,
                        &[(
                            WindowId::PRIMARY,
                            window_extent,
                            wgpu::TextureFormat::Bgra8UnormSrgb,
                        )],
                        &HashSet::new(),
                        Some(PrewarmBudget {
                            max_steps: 1,
                            expired: &mut expired,
                        }),
                        |_owner, _needed| {
                            acquire_called = true;
                            Ok::<Vec<(_, _, crate::SurfaceFrame<'_>)>, AppRunError>(Vec::new())
                        },
                    )
                    .unwrap();
                assert_eq!(
                    submission.prewarm,
                    Some(nara_render_core::gpu::PsoPrewarmReport {
                        planned: 3,
                        resident: 1,
                        compiled: 1,
                        pending: 2,
                        blocking: 2,
                        queued: 2,
                        ..Default::default()
                    })
                );
                assert!(submission.output.is_none());
                assert!(submission.acquired.is_empty());
            });
        })
        .unwrap();
    assert!(!acquire_called, "prewarm slice must not acquire a surface");
    assert_eq!(steps.get(), 1);
    assert_eq!(aborts.get(), 1);
}

#[test]
fn first_frame_requires_a_completed_presentation_and_retries_rejections() {
    use GpuWorkStatus::*;
    use std::{cell::Cell, rc::Rc};
    let timeline = StartupTimeline::default();
    timeline.enter(StartupPhase::FirstFrame);
    let mut first = FirstFrame::default();
    let status = |ticket: &Rc<Cell<GpuWorkStatus>>| ticket.get();
    for rejection in [Failed, Cancelled] {
        let ticket = Rc::new(Cell::new(Pending));
        assert!(!first.observe(Some(&ticket), status, &timeline));
        assert!(!first.observe(None, status, &timeline));
        ticket.set(rejection);
        assert!(first.observe(None, status, &timeline));
        assert!(first.starting());
        assert_eq!(timeline.latest().unwrap().phase, StartupPhase::FirstFrame);
    }
    let earlier = Rc::new(Cell::new(Pending));
    let next = Rc::new(Cell::new(Pending));
    assert!(!first.observe(Some(&earlier), status, &timeline));
    assert!(!first.observe(Some(&next), status, &timeline));
    earlier.set(Cancelled);
    assert!(!first.observe(None, status, &timeline));
    assert!(first.starting());
    next.set(Complete);
    assert!(!first.observe(None, status, &timeline));
    assert_eq!(timeline.latest().unwrap().phase, StartupPhase::Interactive);
    assert!(!first.starting());
    assert!(!first.observe(Some(&Rc::new(Cell::new(Failed))), status, &timeline));
}

#[test]
fn partial_desktop_targets_publish_only_after_retry() {
    use nara_render_core::{
        ExtractedViews, OverrideSnapshot, RenderFrameBuilder, RenderFrameSourceGeneration,
        ViewOverrides,
    };
    for window_count in 0..=2 {
        let mut world = World::new();
        let id = RenderViewId::try_acquire().unwrap();
        let mut table = ViewOverrides::default();
        table.begin(1);
        table.insert(id, 1u32);
        assert!(table.commit(1));
        table.begin(2);
        table.insert(id, 2);
        let mut frozen = OverrideSnapshot::new(2);
        frozen.capture(&table);
        world.insert_resource(table);
        let mut views = ExtractedViews::default();
        views.set_overrides(frozen);
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let windows: Vec<_> = (0..window_count)
            .map(|index| {
                let mut w = Window::new("target", WindowResolution::new(16, 16));
                w.id = WindowId::new(index + 1);
                w
            })
            .collect();
        let images: Vec<_> = (window_count..2)
            .map(|_| {
                RenderImagePacket::new(
                    RenderImage2d::allocate_handle().unwrap(),
                    Extent2d::new(16, 16).unwrap(),
                )
                .unwrap()
            })
            .collect();
        let frame = || {
            let mut builder = RenderFrameBuilder::new(source, 5, &views);
            for window in &windows {
                builder.add_window(window, true);
            }
            for &image in &images {
                builder.add_image(image);
            }
            builder.build().unwrap()
        };
        let mut publication = TargetPublication::default();
        let first = frame();
        let success = first.packets()[0].target().logical_id();
        let epoch = DeviceLifecycle::default().begin_request().unwrap();
        let previous = DeviceLifecycle::default().begin_request().unwrap();
        assert!(!publication.track(previous, first.packets(), [success]));
        assert!(!publication.track(epoch, first.packets(), []));
        assert!(publication.submitted.is_empty());
        assert!(!publication.track(epoch, first.packets(), [success]));
        publication.revoke();
        assert!(publication.epoch.is_none() && publication.submitted.is_empty());
        let mut renderer = test_renderer();
        let textures: Vec<_> = windows.iter().map(|_| test_attachment(&renderer)).collect();
        let attachments: Vec<_> = windows
            .iter()
            .zip(&textures)
            .map(|(w, v)| (w.id, attachment(v)))
            .collect();
        for (index, attempt) in [first, frame()].into_iter().enumerate() {
            let mut output = renderer
                .render_frame(&world, &attempt, &attachments)
                .unwrap();
            let target = attempt.packets()[index].target();
            if matches!(target, RenderFrameTarget::Window(_)) {
                renderer
                    .present_window(&mut world, &mut output.report, target)
                    .unwrap();
            }
            publication.observe(
                &mut world,
                &output.report,
                attempt.packets(),
                [target.logical_id()],
            );
            renderer.poll_gpu().unwrap();
            publication.settle(&mut world);
            if index == 0 {
                assert_eq!(world.resource::<ViewOverrides<u32>>().get(id), Some(&1));
            }
        }
        assert_eq!(world.resource::<ViewOverrides<u32>>().get(id), Some(&2));
    }
}

#[test]
fn desktop_pipeline_cache_resolution_respects_world_explicit_disable_over_driver_override() {
    let fp = nara_render_core::gpu::default_pipeline_cache_fingerprint("desktop-test");
    let driver_cfg = PipelineCacheConfig::in_dir("driver-cache", "driver_app", fp);
    let world_cfg = PipelineCacheConfig::in_dir("world-cache", "world_app", fp);
    let driver = DesktopPresentationDriver::default().with_pipeline_cache(driver_cfg.clone());

    // World explicit `PipelineCacheConfig::disabled()` must beat driver `.with_pipeline_cache(...)`.
    let mut world = World::new();
    world.insert_resource(GpuDeviceRequirements {
        pipeline_cache: Some(PipelineCacheConfig::disabled()),
        ..Default::default()
    });
    let resolved = driver.resolve_device_requirements(&mut world);
    assert_eq!(
        resolved.pipeline_cache,
        Some(PipelineCacheConfig::disabled())
    );

    // World explicit enabled config also beats driver override.
    world.insert_resource(GpuDeviceRequirements {
        pipeline_cache: Some(world_cfg.clone()),
        ..Default::default()
    });
    let resolved = driver.resolve_device_requirements(&mut world);
    assert_eq!(resolved.pipeline_cache, Some(world_cfg));

    // When World leaves `pipeline_cache: None`, driver override applies.
    world.insert_resource(GpuDeviceRequirements::default());
    let resolved = driver.resolve_device_requirements(&mut world);
    assert_eq!(resolved.pipeline_cache, Some(driver_cfg));

    // When neither World nor driver sets one, desktop default config applies.
    let default_driver = DesktopPresentationDriver::default();
    let expected_default = desktop_pipeline_cache_config(&mut world);
    let resolved = default_driver.resolve_device_requirements(&mut world);
    assert_eq!(resolved.pipeline_cache, Some(expected_default));
}

fn publish_mock(
    lease: &nara_window::backend::WindowSurfaceLease,
    stamp: WindowPresentationStamp,
    signal: &Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    let _operation = lease.lock_operations();
    let Some(p) = lease.acquire_for_revision(
        stamp.surface,
        stamp.gpu_epoch,
        stamp.external_texture_revision,
    ) else {
        return false;
    };
    let Some(r) = lease.consume_permit(p, stamp.gpu_epoch, stamp) else {
        lease.discard_permit(p);
        return false;
    };
    lease.confirm_presented(r, signal)
}

#[test]
fn only_confirmed_presentations_reset_bounded_recovery_deadlines() {
    use nara_window::RecoveryDomain;
    for (domain, delays) in [
        (RecoveryDomain::Surface, &[16, 32, 64, 128, 256, 512][..]),
        (RecoveryDomain::Gpu, &[100, 250, 500, 1000][..]),
    ] {
        let machine = Lifecycle::default();
        let origin = Instant::now();
        machine.advance_clock(origin);
        let window = WindowId::PRIMARY;
        let generation = nara_window::WindowGeneration::allocate().unwrap();
        let epoch = std::num::NonZeroU64::MIN;
        for event in [
            Event::ApplicationResumed,
            Event::WindowCreated { window, generation },
            Event::ViewportChanged {
                window,
                generation,
                metrics: nara_window::WindowViewportMetrics::from_resolution(
                    WindowResolution::default(),
                    1,
                )
                .unwrap(),
            },
            Event::DeviceAvailable { epoch },
            Event::SurfaceBound {
                stamp: WindowSurfaceStamp::offscreen(window, 1, 1),
            },
        ] {
            machine.record(event).unwrap();
        }
        let state = |m: &Lifecycle| {
            if domain == RecoveryDomain::Gpu {
                m.gpu()
            } else {
                m.window(window).unwrap().recovery
            }
        };
        let lose = |m: &Lifecycle| {
            if domain == RecoveryDomain::Gpu {
                m.record(Event::DeviceLost {
                    epoch: m.snapshot(None).gpu_epoch.unwrap(),
                })
                .unwrap();
            } else {
                surface_lost(m, window).unwrap();
            }
            m.record(Event::RetirementFinished).unwrap();
        };
        let mut now = origin;
        lose(&machine);
        for (i, &ms) in delays.iter().enumerate() {
            let deadline = now + Duration::from_millis(ms);
            machine.advance_clock(deadline - Duration::from_millis(1));
            assert!(
                machine
                    .dispatch_due(state(&machine).scheduled)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(state(&machine).attempts as usize, i);
            let mut progress = WinitPresentationProgress::default();
            progress.include_recovery(&machine, origin);
            assert_eq!(progress.next_wake, Some(deadline));
            machine
                .record(Event::OcclusionChanged {
                    window,
                    occluded: true,
                })
                .unwrap();
            assert_eq!(machine.next_wake(), None);
            machine
                .record(Event::OcclusionChanged {
                    window,
                    occluded: false,
                })
                .unwrap();
            now = deadline;
            machine.advance_clock(now);
            assert!(
                machine
                    .dispatch_due(state(&machine).scheduled)
                    .unwrap()
                    .is_some()
            );
            let ticket = state(&machine).in_flight.unwrap();
            assert_eq!(state(&machine).attempts as usize, i + 1);
            machine
                .record(Event::RecoveryFinished {
                    ticket,
                    result: RecoveryResult::Failed,
                })
                .unwrap();
        }
        assert!(check_recovery(&machine, window).is_err());
        assert_eq!(
            check_recovery(&machine, WindowId::new(2)).is_err(),
            domain == RecoveryDomain::Gpu
        );
        for _ in 0..10000 {
            lose(&machine);
            assert_eq!(state(&machine).phase, Phase::Exhausted);
            assert_eq!(machine.next_wake(), None);
        }
    }
}

#[test]
fn startup_and_repeated_acquisition_failures_have_a_terminal_boundary() {
    for (gpu, rebind) in [(true, false), (false, false), (false, true)] {
        let machine = Lifecycle::default();
        let window = WindowId::PRIMARY;
        let generation = nara_window::WindowGeneration::allocate().unwrap();
        machine.record(Event::ApplicationResumed).unwrap();
        machine
            .record(Event::WindowCreated { window, generation })
            .unwrap();
        machine
            .record(Event::ViewportChanged {
                window,
                generation,
                metrics: nara_window::WindowViewportMetrics::from_resolution(
                    WindowResolution::default(),
                    1,
                )
                .unwrap(),
            })
            .unwrap();
        if gpu {
            machine.record(Event::DeviceRequestFailed).unwrap();
        } else if rebind {
            machine
                .record(Event::SurfaceBound {
                    stamp: WindowSurfaceStamp::offscreen(window, 1, 1),
                })
                .unwrap();
            surface_lost(&machine, window).unwrap();
            surface_retired(&machine, window).unwrap();
        } else {
            machine
                .record(Event::SurfaceCreationFailed { window })
                .unwrap();
        }
        for i in 0..if gpu { 4 } else { 6 } {
            assert!(check_recovery(&machine, window).is_ok());
            let (due, ticket) = machine.next_retry().unwrap();
            machine.record_at(Event::RetryDue { ticket }, due).unwrap();
            let result = if rebind {
                RecoveryResult::Recovered(std::num::NonZeroU64::new(i + 2).unwrap())
            } else {
                RecoveryResult::Failed
            };
            machine
                .record(Event::RecoveryFinished { ticket, result })
                .unwrap();
            if rebind {
                surface_lost(&machine, window).unwrap();
                surface_retired(&machine, window).unwrap();
            }
        }
        assert!(machine.next_wake().is_none());
        let mut runtime = desktop_runtime(None, true);
        runtime.drive(Duration::ZERO).unwrap();
        runtime
            .with_driver_scope(|scope| scope.with_world_mut(|w| w.insert_resource(machine)))
            .unwrap();
        let mut driver = DesktopPresentationDriver::default();
        let error = driver
            .maintain(
                &mut runtime,
                &BackendWindowHandles::default(),
                Instant::now(),
            )
            .unwrap_err();
        assert!(error.to_string().contains(if gpu {
            "GPU device recovery exhausted"
        } else {
            "primary window surface recovery exhausted"
        }));
    }
}

#[cfg(not(feature = "timestamp-support"))]
#[test]
#[ignore = "requires a native Vulkan adapter with timestamps"]
fn disabled_profiler_ignores_render_stats_environment() {
    if std::env::var_os("NARA_RENDER_STATS").as_deref() != Some(std::ffi::OsStr::new("1")) {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "disabled_profiler_ignores_render_stats_environment",
            ])
            .env("NARA_RENDER_STATS", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let mut driver = DesktopPresentationDriver::default();
    let mut world = World::new();
    world.init_resource::<Lifecycle>();
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    assert!(driver.ensure_renderer(&mut world, instance, None).unwrap());
    let device = driver.renderer.as_ref().unwrap().context().device();
    assert!(!device.features().contains(wgpu::Features::TIMESTAMP_QUERY));
    assert_eq!(device.get_internal_counters().hal.query_sets.read(), 0);
}

fn noop_instance() -> wgpu::Instance {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    desc.backend_options.noop.features = Some(wgpu::Features::empty());
    wgpu::Instance::new(desc)
}

fn test_renderer() -> Renderer {
    Renderer::new(GpuContext::request(noop_instance(), None).unwrap())
}
fn test_attachment(renderer: &Renderer) -> wgpu::TextureView {
    renderer
        .context()
        .device()
        .create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 16,
                height: 16,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
        .create_view(&Default::default())
}
fn attachment(view: &wgpu::TextureView) -> nara_render_core::gpu::RenderTargetView<'_> {
    nara_render_core::gpu::RenderTargetView {
        view,
        extent: Extent2d::new(16, 16).unwrap(),
        format: wgpu::TextureFormat::Rgba8Unorm,
    }
}

#[test]
fn expired_dependency_between_worker_recording_and_return_never_presents() {
    use nara_window::backend::WindowHandleProvider;
    let mut renderer = test_renderer();
    let mut world = World::new();
    world.insert_resource(nara_render_settings::RenderThreadingConfig {
        mode: nara_render_settings::RenderThreadingMode::Pipelined,
    });
    let window = Window::new("consumer", WindowResolution::new(16, 16));
    let handles = BackendWindowHandles::default();
    handles
        .insert_with_resolution(
            window.id,
            WindowHandleProvider::new(Arc::new(FakeNative)),
            window.resolution,
        )
        .unwrap();
    let (_owner, lease) = handles.acquire_surface(window.id).unwrap().into_parts();
    let stamp = WindowPresentationStamp {
        surface: lease.ready().unwrap().stamp,
        gpu_epoch: renderer.context().epoch().nonzero(),
        frame_index: 1,
        presentation_sequence: 1,
        external_texture_revision: None,
    };
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let mut targets = RenderImageTargets::default();
    targets.insert(image);
    targets.add_dependency(RenderTargetDependency {
        producer: image.image(),
        consumer: RenderTarget::Window(window.id),
    });
    world.insert_resource(targets);
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image_targets(world.resource());
    builder.add_window(&window, true);
    let frame = builder.build().unwrap();
    let target = frame
        .packet(RenderTarget::Window(window.id))
        .unwrap()
        .target();
    let view = test_attachment(&renderer);
    let job = renderer
        .extract_pipelined_frame(&world, &frame, &[(window.id, attachment(&view))])
        .unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let gate = barrier.clone();
    let mut worker = crate::pipelined::PipelinedRenderWorker::new().unwrap();
    assert!(
        worker
            .submit_with_present(renderer, job, move |_, _| {
                gate.wait();
                gate.wait();
            })
            .unwrap()
            .is_none()
    );
    barrier.wait();
    world
        .resource_mut::<RenderImageTargets>()
        .remove(image.image());
    barrier.wait();
    let mut reply = worker.flush_and_sync().unwrap().unwrap();
    reply
        .renderer
        .finish_pipelined_output(&mut world, reply.output.as_mut().unwrap())
        .unwrap();
    let mut count = 0;
    let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if should_present(&reply.output, &frame, window.id) {
        count += 1;
        assert!(publish_mock(&lease, stamp, &signal));
    }
    assert_eq!(count, 0);
    assert!(handles.current_presentation(window.id).is_none());
    let report = reply.output.unwrap().report;
    assert!(report.recorded_packet(target).is_some());
    assert!(report.presentation_stamp(target).is_none());
    let mut publication = TargetPublication::default();
    publication.observe(
        &mut world,
        &report,
        frame.packets(),
        frame
            .packets()
            .iter()
            .filter(|p| report.published(p.target()))
            .map(|p| p.target().logical_id()),
    );
    assert!(publication.submitted.is_empty());
}

#[test]
fn first_hook_error_still_settles_sibling_receipt_picking_and_ime() {
    use nara_render_core::{
        ViewPipelineId, WorldPointer,
        gpu::{
            RenderPass, RenderPassContext, RenderPresentationHook, RenderViewPass, ViewGraph,
            ViewPassResources, ViewStepId,
        },
        graph::PassId,
    };
    use nara_window::{WindowImeClient, WindowImeState, backend::WindowHandleProvider};
    use std::sync::Mutex;
    struct View;
    impl RenderViewPass for View {
        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(
                PassId("test.camera"),
                ViewStepId::new("camera"),
                &[],
                &[color],
            );
            graph.set_scene_color(color);
            Ok(())
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: ViewStepId,
            _: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }
    #[derive(Default)]
    struct Trace {
        pending: HashSet<WindowId>,
        invalidated: Vec<WindowId>,
        presented: Vec<WindowId>,
    }
    struct Hook(bool, Arc<Mutex<Trace>>);
    impl RenderPass for Hook {
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Ok(())
        }
        fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
            Some(self)
        }
    }
    impl RenderPresentationHook for Hook {
        fn on_window_submitted(&mut self, _: &World, frame: &RenderFramePacket) {
            self.1
                .lock()
                .unwrap()
                .pending
                .insert(frame.presentation_window().unwrap().id);
        }
        fn on_presented(
            &mut self,
            _: &mut World,
            frame: &RenderFramePacket,
        ) -> Result<(), WgpuRenderError> {
            let id = frame.presentation_window().unwrap().id;
            if self.0 && id == WindowId::PRIMARY {
                return Err(WgpuRenderError::InvalidTarget("first hook"));
            }
            let mut trace = self.1.lock().unwrap();
            assert!(trace.pending.remove(&id));
            trace.presented.push(id);
            Ok(())
        }
        fn on_surface_invalidated(&mut self, _: &mut World, id: WindowId) {
            let mut trace = self.1.lock().unwrap();
            trace.pending.remove(&id);
            trace.invalidated.push(id);
        }
    }
    let mut renderer = test_renderer();
    let epoch = renderer.context().epoch().nonzero();
    let logs = [
        Arc::new(Mutex::new(Trace::default())),
        Arc::new(Mutex::new(Trace::default())),
    ];
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_2D, View)
        .unwrap();
    for (i, label) in ["first", "second"].into_iter().enumerate() {
        renderer
            .passes_mut()
            .register_overlay(PassId(label), Hook(i == 0, logs[i].clone()))
            .unwrap();
    }
    let mut world = World::new();
    let handles = BackendWindowHandles::default();
    let machine = Lifecycle::default();
    machine.record(Event::ApplicationResumed).unwrap();
    machine.record(Event::DeviceAvailable { epoch }).unwrap();
    let mut views = ExtractedViews::default();
    let mut windows = Vec::new();
    let mut outcomes = Vec::new();
    let mut leases = Vec::new();
    let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let a = WindowId::PRIMARY;
    let b = WindowId::new(42);
    let extent = Extent2d::new(16, 16).unwrap();
    for id in [a, b] {
        let mut window = Window::new("test", WindowResolution::new(16, 16));
        window.id = id;
        handles
            .insert_with_resolution(
                id,
                WindowHandleProvider::new(Arc::new(FakeNative)),
                window.resolution,
            )
            .unwrap();
        let (owner, lease) = handles.acquire_surface(id).unwrap().into_parts();
        let surface = lease.ready().unwrap().stamp;
        let generation = handles.window_generation(id).unwrap();
        for event in [
            Event::WindowCreated {
                window: id,
                generation,
            },
            Event::ViewportChanged {
                window: id,
                generation,
                metrics: nara_window::WindowViewportMetrics::from_resolution(
                    window.resolution,
                    surface.geometry.get(),
                )
                .unwrap(),
            },
            Event::SurfaceBound { stamp: surface },
        ] {
            machine.record(event).unwrap();
        }
        let stamp = WindowPresentationStamp {
            surface,
            gpu_epoch: epoch,
            frame_index: 7,
            presentation_sequence: 1,
            external_texture_revision: None,
        };
        let permit = lease.acquire_permit(surface, epoch).unwrap();
        let receipt = lease.consume_permit(permit, epoch, stamp).unwrap();
        assert!(lease.confirm_presented(receipt, &signal));
        leases.push((owner, lease));
        outcomes.push((
            id,
            extent,
            (wgpu::PresentMode::Fifo, permit, Ok(Some(stamp))),
        ));
        let viewport = ViewportRect::from_extent(extent).unwrap();
        views.push(ExtractedView {
            view_layers: Default::default(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::Window(id),
            viewport,
            mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2., viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(nara_render_core::Color::BLACK),
        });
        world.spawn((
            window.clone(),
            WindowImeState::default(),
            WindowImeClient::default(),
        ));
        windows.push(window);
    }
    world.insert_resource(machine);
    let mut builder = RenderFrameBuilder::new(
        nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap(),
        7,
        &views,
    );
    for window in &windows {
        builder.add_window(window, true);
    }
    let frame = builder.build().unwrap();
    let first = test_attachment(&renderer);
    let second = test_attachment(&renderer);
    let output = renderer
        .render_frame(
            &world,
            &frame,
            &[(a, attachment(&first)), (b, attachment(&second))],
        )
        .unwrap();
    let mut driver = DesktopPresentationDriver {
        renderer: Some(renderer),
        ..Default::default()
    };
    let state = DrawState {
        frame,
        index: 7,
        eligible: Default::default(),
        images: Default::default(),
        image_packets: Default::default(),
        configured: vec![],
        invalidated: vec![],
        detached: vec![],
        busy: vec![],
        acquire_called: true,
        present_wait_ns: 0,
    };
    let err = driver
        .finish_draw(&mut world, &handles, state, Some(Ok(output)), outcomes)
        .unwrap_err();
    assert!(err.to_string().contains("first hook"));
    for log in logs {
        let trace = log.lock().unwrap();
        assert!(trace.pending.is_empty());
        assert_eq!(trace.invalidated, [a]);
        assert_eq!(trace.presented, [b]);
    }
    assert_eq!(
        driver.publication.submitted,
        HashSet::from([RenderTarget::Window(b)])
    );
    for id in [a, b] {
        let expected = (id == b).then_some(7);
        assert_eq!(
            handles.current_presentation(id).map(|s| s.frame_index),
            expected
        );
        assert_eq!(
            world
                .resource::<Lifecycle>()
                .window(id)
                .unwrap()
                .last_presented
                .map(|s| s.frame_index),
            expected
        );
        assert_eq!(
            world
                .resource::<DesktopPresentation>()
                .presented_in(id)
                .map(|s| s.frame_index),
            expected
        );
        assert_eq!(
            world
                .query::<(&Window, &PresentedWindowIme)>()
                .iter(&world)
                .any(|(w, _)| w.id == id),
            id == b
        );
        let mut pointer = nara_ecs::bevy_ecs::system::SystemState::<WorldPointer>::new(&mut world);
        assert_eq!(pointer.get(&world).unwrap().frame_index(id), expected);
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
#[test]
fn surface_unwind_reports_failure_once_and_releases_the_retirement_gate() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let (finished, receiver) = std::sync::mpsc::channel();
    let mut driver = DesktopPresentationDriver {
        surface_retirement: SurfaceRetirementBarrier(Some(receiver)),
        ..Default::default()
    };
    assert!(driver.retirement_pending().unwrap());
    let completion = SurfaceRetirement {
        finished,
        wake: None,
    };
    let result = catch_unwind(AssertUnwindSafe(move || {
        let _completion = completion;
        panic!("surface drop");
    }));
    assert!(result.is_err());
    assert!(driver.retirement_pending().is_err());
    assert!(!driver.retirement_pending().unwrap());
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn prewarm_bootstrap_publishes_only_validated_keys_and_waits_for_gpu_completion() {
    use nara_render_core::gpu::{PsoPrewarmOutcome, PsoPrewarmQueue};
    let timeline = StartupTimeline::default();
    let mut queue = PsoPrewarmQueue::default();
    queue.begin().extend(0..2);
    let dispatched = queue.step(Some(2), |_| PsoPrewarmOutcome::Pending);
    timeline.prewarm(dispatched);
    assert_eq!(timeline.latest().unwrap().completed, 0);
    let verified = queue.step(Some(1), |_| PsoPrewarmOutcome::Resident { cache_hit: true });
    timeline.prewarm(verified);
    timeline.prewarm(dispatched);
    let progress = timeline.latest().unwrap();
    assert_eq!(
        (progress.phase, progress.completed, progress.total),
        (StartupPhase::PipelinePrewarm, 2, Some(2))
    );
    timeline.enter(StartupPhase::FirstFrame);
    let mut first = FirstFrame::default();
    first.observe(Some(&1), |_| GpuWorkStatus::Pending, &timeline);
    timeline.prewarm(verified);
    assert_eq!(timeline.latest().unwrap().phase, StartupPhase::FirstFrame);
    first.observe(None, |_| GpuWorkStatus::Complete, &timeline);
    assert_eq!(timeline.latest().unwrap().phase, StartupPhase::Interactive);
}

#[test]
fn degraded_desktop_requirements_settle_the_dispatched_ticket() {
    let mut driver = DesktopPresentationDriver::default();
    driver.transition.history.stats.breaker = crate::GpuBreakerState::Degraded;
    let mut world = World::new();
    let machine = Lifecycle::default();
    machine.record(Event::ApplicationResumed).unwrap();
    machine.record(Event::DeviceRequestFailed).unwrap();
    let (deadline, ticket) = machine.next_retry().unwrap();
    machine
        .record_at(Event::RetryDue { ticket }, deadline)
        .unwrap();
    assert_eq!(machine.gpu().in_flight, Some(ticket));
    world.insert_resource(machine);
    world.insert_resource(GpuDeviceRequirements {
        required_features: wgpu::Features::EXPERIMENTAL_RAY_QUERY,
        ..Default::default()
    });
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    assert!(
        driver
            .ensure_renderer(&mut world, wgpu::Instance::new(desc), None)
            .is_err()
    );
    assert!(world.resource::<Lifecycle>().gpu().in_flight.is_none());
    let stats = world.resource::<crate::GpuRecoveryStats>();
    assert_eq!(
        stats.fault,
        Some(crate::GpuRecoveryFault::IncompatibleRequirements)
    );
    assert_eq!(*stats, driver.transition.history.stats);
}

#[test]
fn synchronous_device_loss_before_callback_retires_the_draw() {
    use nara_render_core::gpu::{RenderPass, RenderPassContext};
    struct LoseDevice;
    impl RenderPass for LoseDevice {
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Err(WgpuRenderError::DeviceLost)
        }
    }

    // A registered image exercises desktop submission without a native swapchain.
    let mut runtime = desktop_runtime(None, false);
    let mut driver = DesktopPresentationDriver::default();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.resource_mut::<RenderImageTargets>().insert(
                    RenderImagePacket::new(
                        RenderImage2d::allocate_handle().unwrap(),
                        Extent2d::new(8, 8).unwrap(),
                    )
                    .unwrap(),
                );
                assert!(
                    driver
                        .ensure_renderer(world, noop_instance(), None)
                        .unwrap()
                );
                let renderer = driver.renderer.as_mut().unwrap();
                assert!(!renderer.context().is_lost());
                renderer
                    .passes_mut()
                    .register_overlay(nara_render_core::graph::PassId("loss"), LoseDevice)
                    .unwrap();
            })
        })
        .unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();
    driver
        .maintain(
            &mut runtime,
            &BackendWindowHandles::default(),
            Instant::now(),
        )
        .unwrap();
    assert_eq!(runtime.state(), RuntimeState::Running);
    let world = runtime.world();
    assert!(driver.renderer.is_none());
    assert_eq!(driver.device.state(), DeviceLifecycleState::Starting);
    assert_eq!(world.resource::<crate::GpuRecoveryStats>().device_losses, 1);
    assert!(world.resource::<DesktopPresentation>().is_device_lost());
    assert!(matches!(
        world.resource::<Lifecycle>().gpu().phase,
        Phase::Backoff | Phase::WaitingForRetirement
    ));
}

#[test]
fn closed_secondary_is_pruned_and_subsequent_draws_do_not_invalidate_it() {
    use nara_render_core::gpu::{RenderPass, RenderPassContext, RenderPresentationHook};
    use nara_window::backend::WindowHandleProvider;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Counter(WindowId, Arc<AtomicUsize>);
    impl RenderPass for Counter {
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Ok(())
        }
        fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
            Some(self)
        }
    }
    impl RenderPresentationHook for Counter {
        fn on_presented(
            &mut self,
            _: &mut World,
            _: &RenderFramePacket,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
        fn on_surface_invalidated(&mut self, _: &mut World, id: WindowId) {
            if id == self.0 {
                self.1.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let mut runtime = desktop_runtime(None, false);
    runtime.drive(Duration::ZERO).unwrap();
    let generation = runtime.generation();
    let handles = BackendWindowHandles::default();
    let id = WindowId::new(42);
    let count = Arc::new(AtomicUsize::default());
    let mut renderer = test_renderer();
    renderer
        .passes_mut()
        .register_overlay(
            nara_render_core::graph::PassId("counter"),
            Counter(id, count.clone()),
        )
        .unwrap();
    let mut driver = DesktopPresentationDriver {
        renderer: Some(renderer),
        ..Default::default()
    };
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let secondary = world
                    .spawn(Window {
                        id,
                        ..Window::default()
                    })
                    .id();
                driver.surfaces.entry(id).or_default();
                let unregistered = WindowId::new(43);
                driver.surfaces.entry(unregistered).or_default();
                driver.sync_surfaces(world, &handles).unwrap();
                assert!(!driver.surfaces.contains_key(&unregistered));
                assert!(driver.surfaces.contains_key(&id));
                handles
                    .insert(id, WindowHandleProvider::new(Arc::new(FakeNative)))
                    .unwrap();
                world.despawn(secondary);
                driver.sync_surfaces(world, &handles).unwrap();
                assert!(driver.surfaces.contains_key(&id));
                driver.surfaces.get_mut(&id).unwrap().surface =
                    Some(DesktopSurface::probe(&handles, id));
                handles.request_retirement(id).unwrap();
                driver.sync_surfaces(world, &handles).unwrap();
                handles.release_provider(id).unwrap();
                handles.mark_native_destroyed(id).unwrap();
                driver.sync_surfaces(world, &handles).unwrap();
                assert!(!driver.surfaces.contains_key(&id));
                for index in 2..5 {
                    let redraw = driver.sync_surfaces(world, &handles).unwrap();
                    driver
                        .draw_frame(world, &handles, generation, index, Instant::now(), &redraw)
                        .unwrap();
                }
                assert_eq!(count.load(Ordering::Relaxed), 0);
            })
        })
        .unwrap();
}

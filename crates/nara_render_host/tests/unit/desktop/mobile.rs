use super::*;
use nara_core::MemoryPressureLevel::{Critical, Elevated, Nominal};
use nara_render_core::gpu::RenderMemoryPressure;
use nara_window::{MemoryPressureLevel as Platform, backend::WindowHandleProvider};

#[test]
fn noop_suspension_drops_the_entire_cohort_and_recovers_the_device_and_pressure_floor() {
    let mut runtime = desktop_runtime(None, false);
    let mut authority = nara_window::backend::NativeSurfaceAuthority::default();
    let handles = authority.handles().clone();
    let shared = handles.clone();
    runtime
        .apply_command(move |world: &mut World| world.insert_resource(shared))
        .unwrap();
    let mut driver = DesktopPresentationDriver::default();
    let now = Instant::now();
    let ids = [WindowId::PRIMARY, WindowId::new(42)];
    let instance = noop_instance();
    for id in ids {
        handles
            .insert(id, WindowHandleProvider::new(Arc::new(FakeNative)))
            .unwrap();
    }
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.insert_resource(RenderMemoryPressure(Elevated));
                for id in ids {
                    nara_window::sync_window_lifecycle(world, id).unwrap();
                }
                assert!(
                    driver
                        .ensure_renderer(world, instance.clone(), None)
                        .unwrap()
                );
            })
        })
        .unwrap();
    let epoch = driver
        .renderer
        .as_ref()
        .unwrap()
        .context()
        .epoch()
        .nonzero();
    let mut previous = 0;
    for cycle in 0..3 {
        let machine = runtime.world().resource::<Lifecycle>();
        for id in ids {
            let surface = DesktopSurface::probe(&handles, id);
            let stamp = handles.surface_lifecycle(id).unwrap().stamp;
            assert!(surface.generation() > previous);
            assert_eq!(
                machine.record(Event::SurfaceBound { stamp }).unwrap(),
                TransitionOutcome::Applied
            );
            driver.surfaces.insert(
                id,
                SurfaceSlot {
                    surface: Some(surface),
                    retry: SurfaceRetry::after_attempt(stamp, now),
                    ..Default::default()
                },
            );
        }
        previous = handles
            .surface_lifecycle(ids[0])
            .unwrap()
            .stamp
            .binding
            .get();
        let stale = machine.acquire(ids[0]).unwrap();
        if cycle == 2 {
            machine.record(Event::DeviceLost { epoch }).unwrap();
        }
        authority.suspend_surfaces(Some(machine));
        assert!(handles.verify_suspended().is_err());
        machine.record(Event::ApplicationSuspended).unwrap();
        runtime.suspend_simulation().unwrap();
        driver.suspend(&mut runtime, &handles, now).unwrap();
        handles.verify_suspended().unwrap();
        assert_eq!(driver.in_flight_depth(), 0);
        assert!(
            driver
                .surfaces
                .values()
                .all(|slot| slot.surface.is_none() && slot.retry.is_none())
        );
        assert!(driver.last_frame.is_none());
        if cycle < 2 {
            assert_eq!(
                driver
                    .renderer
                    .as_ref()
                    .unwrap()
                    .effective_memory_pressure(),
                Critical
            );
        } else {
            assert!(driver.renderer.is_none());
            assert_eq!(
                runtime.world().resource::<Lifecycle>().gpu().phase,
                Phase::Backoff
            );
        }
        authority.resume_surfaces().unwrap();
        runtime.resume_simulation(Duration::from_secs(1)).unwrap();
        let machine = runtime.world().resource::<Lifecycle>();
        machine.record(Event::ApplicationResumed).unwrap();
        assert!(!machine.can_acquire(ids[0]));
        assert!(!machine.discard(stale));
        if cycle < 2 {
            let renderer = driver.renderer.as_mut().unwrap();
            crate::sync_host_pressure(
                renderer,
                runtime.world(),
                false,
                &mut driver.resume_serial,
                runtime.resume_simulation_report().resume_serial,
            );
            assert_eq!(renderer.effective_memory_pressure(), Elevated);
        }
    }
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let machine = world.resource::<Lifecycle>();
                machine.advance_clock(now + Duration::from_secs(2));
                assert!(
                    machine
                        .dispatch_due(machine.gpu().scheduled)
                        .unwrap()
                        .is_some()
                );
                assert!(driver.ensure_renderer(world, instance, None).unwrap());
                let renderer = driver.renderer.as_mut().unwrap();
                assert!(renderer.context().epoch().nonzero() > epoch);
                assert_eq!(renderer.effective_memory_pressure(), Elevated);
                for (level, expected) in
                    [(Platform::Critical, Critical), (Platform::Normal, Elevated)]
                {
                    world
                        .resource::<Lifecycle>()
                        .record(Event::MemoryPressure { level })
                        .unwrap();
                    renderer.sync_memory_pressure(world, false);
                    assert_eq!(renderer.effective_memory_pressure(), expected);
                }
                assert_eq!(
                    world.remove_resource::<RenderMemoryPressure>().unwrap().0,
                    Elevated
                );
                for (level, expected) in [
                    (Platform::Warning, Elevated),
                    (Platform::Critical, Critical),
                    (Platform::Normal, Nominal),
                ] {
                    world
                        .resource::<Lifecycle>()
                        .record(Event::MemoryPressure { level })
                        .unwrap();
                    renderer.sync_memory_pressure(world, false);
                    assert_eq!(renderer.effective_memory_pressure(), expected);
                }
            })
        })
        .unwrap();
    assert!(driver.retire(&mut runtime, &handles, &ids, now).unwrap());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerCase {
    Healthy,
    StaleExtraction,
    DeviceLost,
    Panic,
    Stopped,
}

#[test]
fn suspend_reclaims_the_in_flight_renderer_and_clears_pending_frame_state() {
    for case in [
        WorkerCase::Healthy,
        WorkerCase::StaleExtraction,
        WorkerCase::DeviceLost,
        WorkerCase::Panic,
        WorkerCase::Stopped,
    ] {
        suspend_worker(case);
    }
}

struct WorkerFixture {
    runtime: RuntimeInstance,
    authority: nara_window::backend::NativeSurfaceAuthority,
    driver: DesktopPresentationDriver,
    gpu: GpuContext,
    probe: std::sync::Weak<()>,
    worker_alive: std::sync::Weak<()>,
}

fn worker_fixture(case: WorkerCase) -> WorkerFixture {
    let mut runtime = desktop_runtime(None, false);
    let mut authority = nara_window::backend::NativeSurfaceAuthority::default();
    let handles = authority.handles().clone();
    let shared = handles.clone();
    runtime
        .apply_command(move |world: &mut World| world.insert_resource(shared))
        .unwrap();
    let instance = noop_instance();
    let mut renderer = Renderer::new(GpuContext::request(instance.clone(), None).unwrap());
    let window = Window::new("worker", WindowResolution::new(16, 16));
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_window(&window, true);
    let frame = builder.build().unwrap();
    let target = frame
        .packet(RenderTarget::Window(window.id))
        .unwrap()
        .target();
    let view = test_attachment(&renderer);
    handles
        .insert_with_resolution(
            window.id,
            WindowHandleProvider::new(Arc::new(FakeNative)),
            window.resolution,
        )
        .unwrap();
    let surface = DesktopSurface::probe(&handles, window.id);
    let stamp = handles.surface_lifecycle(window.id).unwrap().stamp;
    let held = Arc::new(());
    let probe = Arc::downgrade(&held);
    // Keep the real window lease and a NOOP attachment in the production reply.
    let drawable = drawable::Drawable::probe(surface, renderer.context(), view.clone(), held);
    runtime
        .apply_command(|world: &mut World| {
            world.insert_resource(nara_render_settings::RenderThreadingConfig::new(
                nara_render_settings::RenderThreadingMode::Pipelined,
            ));
        })
        .unwrap();
    let job = renderer
        .extract_pipelined_frame(runtime.world(), &frame, &[(window.id, attachment(&view))])
        .unwrap();
    if matches!(case, WorkerCase::StaleExtraction | WorkerCase::DeviceLost) {
        renderer.cancel_extraction();
        renderer = test_renderer();
    }
    if case == WorkerCase::DeviceLost {
        // An error in the final reply must survive successful device retirement.
        let machine = runtime.world().resource::<Lifecycle>();
        let epoch = renderer.context().epoch().nonzero();
        machine.record(Event::DeviceAvailable { epoch }).unwrap();
        machine.record(Event::DeviceLost { epoch }).unwrap();
        assert_eq!(machine.gpu().phase, Phase::WaitingForRetirement);
    }
    let gpu = renderer.context().clone();
    let (finished, ready) = std::sync::mpsc::channel();
    let mut worker = crate::pipelined::PipelinedRenderWorker::new().unwrap();
    // A sent reply alone does not prove that the render thread has exited.
    thread_local! {
        static THREAD_LIFETIME: std::cell::OnceCell<Arc<()>> = const { std::cell::OnceCell::new() };
    }
    let lifetime = Arc::new(());
    let worker_alive = Arc::downgrade(&lifetime);
    assert!(
        worker
            .submit_with_present(renderer, job, move |_, _| {
                THREAD_LIFETIME.with(|slot| slot.set(lifetime).unwrap());
                finished.send(()).unwrap();
                assert_ne!(case, WorkerCase::Panic, "injected worker failure");
                vec![(window.id, target.extent(), drawable)]
            })
            .unwrap()
            .is_none()
    );
    let mut driver = DesktopPresentationDriver {
        worker: Some(worker),
        pending: Some(DrawState {
            frame,
            index: 1,
            eligible: [(window.id, stamp)].into(),
            images: Default::default(),
            image_packets: Default::default(),
            configured: vec![],
            invalidated: vec![],
            detached: vec![],
            busy: vec![],
            acquire_called: true,
            present_wait_ns: 0,
        }),
        ..Default::default()
    };
    driver.transition.track(&gpu);
    ready.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(driver.in_flight_depth(), 1);
    authority.suspend_surfaces(runtime.world().get_resource());
    if case == WorkerCase::Stopped {
        runtime.request_control(nara_app::RuntimeControl::Stop);
        for _ in 0..8 {
            if runtime.state() == RuntimeState::Stopped {
                break;
            }
            runtime.drive(Duration::ZERO).unwrap();
        }
        assert_eq!(runtime.state(), RuntimeState::Stopped);
    }
    WorkerFixture {
        runtime,
        authority,
        driver,
        gpu,
        probe,
        worker_alive,
    }
}

fn suspend_worker(case: WorkerCase) {
    let WorkerFixture {
        mut runtime,
        authority,
        mut driver,
        gpu,
        probe,
        worker_alive,
    } = worker_fixture(case);
    let handles = authority.handles().clone();
    if case != WorkerCase::Stopped {
        runtime.suspend_simulation().unwrap();
    }
    let result = driver.suspend(&mut runtime, &handles, Instant::now());
    assert_eq!(
        result.is_err(),
        matches!(
            case,
            WorkerCase::StaleExtraction | WorkerCase::DeviceLost | WorkerCase::Panic
        ),
        "{case:?}: {result:?}"
    );
    assert!(probe.upgrade().is_none());
    handles.verify_suspended().unwrap();
    assert!(driver.surfaces.values().all(|slot| slot.surface.is_none()));
    assert!(worker_alive.upgrade().is_none());
    assert_eq!(driver.in_flight_depth(), 0);
    assert!(driver.worker_thread_id().is_none());
    assert!(driver.pending.is_none());
    if case == WorkerCase::DeviceLost {
        assert_eq!(
            runtime.world().resource::<Lifecycle>().gpu().phase,
            Phase::Backoff
        );
    }
    if matches!(case, WorkerCase::Panic | WorkerCase::DeviceLost) {
        assert!(driver.renderer.is_none());
        return;
    }
    if case == WorkerCase::Stopped {
        assert_eq!(
            driver.renderer.as_ref().unwrap().context().epoch(),
            gpu.epoch()
        );
        return;
    }
    assert_eq!(
        driver
            .renderer
            .as_ref()
            .unwrap()
            .effective_memory_pressure(),
        Critical
    );
}

#[test]
fn implicit_drop_joins_the_worker_and_releases_the_surface_owner_even_during_unwind() {
    for unwind in [false, true] {
        let WorkerFixture {
            driver,
            authority,
            probe,
            worker_alive,
            ..
        } = worker_fixture(WorkerCase::Healthy);
        let handles = authority.handles();
        assert!(handles.verify_suspended().is_err());
        assert!(worker_alive.upgrade().is_some());
        assert!(probe.upgrade().is_some());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _driver = driver;
            if unwind {
                panic!("host failed");
            }
        }));
        assert_eq!(result.is_err(), unwind);
        assert!(worker_alive.upgrade().is_none());
        assert!(probe.upgrade().is_none());
        handles.verify_suspended().unwrap();
    }
}

#[test]
fn stopped_runtime_retires_pending_gpu_work_before_acknowledging_shutdown() {
    let WorkerFixture {
        mut driver,
        mut runtime,
        authority,
        gpu,
        probe,
        ..
    } = worker_fixture(WorkerCase::Stopped);
    let handles = authority.handles();
    let now = Instant::now();
    let ticket = gpu.submit([], &[]).unwrap();
    assert!(gpu.callbacks().has_pending_work());
    let owner = gpu.owner().unwrap();
    assert!(!driver.retire(&mut runtime, handles, &[], now).unwrap());
    owner.check_live().unwrap();
    assert!(probe.upgrade().is_none());
    handles.verify_suspended().unwrap();
    drop(owner);
    assert!(driver.retire(&mut runtime, handles, &[], now).unwrap());
    assert_eq!(ticket.status(), GpuWorkStatus::Complete);
    assert!(!gpu.callbacks().has_pending_work());
    assert!(matches!(
        gpu.poll(),
        Err(WgpuRenderError::DeviceUnavailable)
    ));
    assert!(driver.renderer.is_none());
}

#[test]
fn retirement_preserves_the_final_worker_error_across_busy_gpu_polls() {
    let WorkerFixture {
        mut driver,
        mut runtime,
        authority,
        gpu,
        ..
    } = worker_fixture(WorkerCase::StaleExtraction);
    let handles = authority.handles();
    let now = Instant::now();
    let owner = gpu.owner().unwrap();
    for _ in 0..2 {
        assert!(!driver.retire(&mut runtime, handles, &[], now).unwrap());
        owner.check_live().unwrap();
    }
    drop(owner);
    let error = driver.retire(&mut runtime, handles, &[], now).unwrap_err();
    assert_eq!(
        error.to_string(),
        desktop_error(WgpuRenderError::StaleExtraction).to_string()
    );
    assert!(matches!(
        gpu.poll(),
        Err(WgpuRenderError::DeviceUnavailable)
    ));
    assert!(driver.renderer.is_none());
    handles.verify_suspended().unwrap();
    assert!(driver.retire(&mut runtime, handles, &[], now).unwrap());
}

#[cfg(all(
    feature = "dev-runtime",
    any(target_os = "linux", target_os = "macos", windows)
))]
#[test]
fn supervised_suspend_reclaims_drawables_blocks_slots_and_retires_loss() {
    let WorkerFixture {
        mut runtime,
        authority,
        driver,
        gpu,
        probe,
        worker_alive,
    } = worker_fixture(WorkerCase::Healthy);
    let mut presentation = dev_session::SupervisedPresentation::default();
    presentation.driver = driver;
    let machine = runtime.world().resource::<Lifecycle>();
    let epoch = gpu.epoch().nonzero();
    machine.record(Event::DeviceAvailable { epoch }).unwrap();
    machine.record(Event::DeviceLost { epoch }).unwrap();
    runtime.suspend_simulation().unwrap();
    presentation
        .suspend(&mut runtime, authority.handles(), Instant::now())
        .unwrap();
    authority.handles().verify_suspended().unwrap();
    assert!(probe.upgrade().is_none() && worker_alive.upgrade().is_none());
    let driver = &presentation.driver;
    assert!(driver.worker.is_none() && driver.pending.is_none());
    let slot = &driver.surfaces[&WindowId::PRIMARY];
    assert!(slot.blocked && slot.surface.is_none() && slot.retry.is_none());
    assert!(driver.renderer.is_none());
    assert_eq!(
        runtime.world().resource::<Lifecycle>().gpu().phase,
        Phase::Backoff
    );
}

#[test]
fn suspend_with_inflight_worker_synchronous_device_loss_recovers_cleanly() {
    use nara_render_core::gpu::{RenderPass, RenderPassContext};
    struct LoseDevice;
    impl RenderPass for LoseDevice {
        fn pipelined_transfer(
            &self,
        ) -> Option<nara_render_core::gpu::post_process::RenderPassTransfer> {
            Some(|pass| {
                let pass: Box<dyn std::any::Any> = pass;
                pass.downcast::<Self>().expect("registered pass type")
            })
        }

        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Err(WgpuRenderError::DeviceLost)
        }
    }

    let mut runtime = desktop_runtime(None, false);
    let mut authority = nara_window::backend::NativeSurfaceAuthority::default();
    let handles = authority.handles().clone();
    let shared = handles.clone();
    runtime
        .apply_command(move |world: &mut World| world.insert_resource(shared))
        .unwrap();
    let instance = noop_instance();
    let mut renderer = Renderer::new(GpuContext::request(instance, None).unwrap());
    renderer
        .passes_mut()
        .register_overlay(nara_render_core::graph::PassId("loss"), LoseDevice)
        .unwrap();
    let window = Window::new("worker-loss", WindowResolution::new(16, 16));
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_window(&window, true);
    let frame = builder.build().unwrap();
    let target = frame
        .packet(RenderTarget::Window(window.id))
        .unwrap()
        .target();
    let view = test_attachment(&renderer);
    handles
        .insert_with_resolution(
            window.id,
            WindowHandleProvider::new(Arc::new(FakeNative)),
            window.resolution,
        )
        .unwrap();
    let surface = DesktopSurface::probe(&handles, window.id);
    let stamp = handles.surface_lifecycle(window.id).unwrap().stamp;
    let held = Arc::new(());
    let probe = Arc::downgrade(&held);
    let drawable = drawable::Drawable::probe(surface, renderer.context(), view.clone(), held);
    runtime
        .apply_command(|world: &mut World| {
            world.insert_resource(nara_render_settings::RenderThreadingConfig::new(
                nara_render_settings::RenderThreadingMode::Pipelined,
            ));
        })
        .unwrap();
    let job = renderer
        .extract_pipelined_frame(runtime.world(), &frame, &[(window.id, attachment(&view))])
        .unwrap();
    let gpu = renderer.context().clone();
    assert!(!gpu.is_lost());
    let machine = runtime.world().resource::<Lifecycle>();
    machine
        .record(Event::DeviceAvailable {
            epoch: gpu.epoch().nonzero(),
        })
        .unwrap();
    let (finished, ready) = std::sync::mpsc::channel();
    let mut worker = crate::pipelined::PipelinedRenderWorker::new().unwrap();
    assert!(
        worker
            .submit_with_present(renderer, job, move |_, _| {
                finished.send(()).unwrap();
                vec![(window.id, target.extent(), drawable)]
            })
            .unwrap()
            .is_none()
    );
    let mut driver = DesktopPresentationDriver {
        worker: Some(worker),
        pending: Some(DrawState {
            frame,
            index: 1,
            eligible: [(window.id, stamp)].into(),
            images: Default::default(),
            image_packets: Default::default(),
            configured: vec![],
            invalidated: vec![],
            detached: vec![],
            busy: vec![],
            acquire_called: true,
            present_wait_ns: 0,
        }),
        ..Default::default()
    };
    driver.transition.track(&gpu);
    ready.recv_timeout(Duration::from_secs(10)).unwrap();
    authority.suspend_surfaces(runtime.world().get_resource());
    runtime.suspend_simulation().unwrap();

    // Suspend must recover from in-flight synchronous DeviceLost instead of failing the app.
    driver
        .suspend(&mut runtime, &handles, Instant::now())
        .unwrap();
    assert!(probe.upgrade().is_none());
    handles.verify_suspended().unwrap();
    assert!(driver.worker.is_none() && driver.pending.is_none());
    assert!(driver.renderer.is_none());
    assert_eq!(
        runtime.world().resource::<Lifecycle>().gpu().phase,
        Phase::Backoff
    );
}

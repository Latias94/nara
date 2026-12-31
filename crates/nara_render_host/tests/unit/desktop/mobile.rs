use super::*;
use nara_core::MemoryPressureLevel::{Critical, Elevated, Nominal};
use nara_render_core::gpu::RenderMemoryPressure;
use nara_window::{MemoryPressureLevel as Platform, backend::WindowHandleProvider};
use wgpu::rwh;

// A pointer-free handle for the NOOP backend, which never consults a native display.
struct NoopWindow(u32);
impl rwh::HasDisplayHandle for NoopWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        Ok(rwh::DisplayHandle::web())
    }
}
impl rwh::HasWindowHandle for NoopWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        // SAFETY: this handle only carries the ID held by the provider for this borrow.
        Ok(unsafe { rwh::WindowHandle::borrow_raw(rwh::WebWindowHandle::new(self.0).into()) })
    }
}

#[test]
fn noop_suspension_drops_the_entire_cohort_and_recovers_the_device_and_pressure_floor() {
    let mut runtime = desktop_runtime(None, false);
    let handles = runtime.world().resource::<BackendWindowHandles>().clone();
    let mut driver = DesktopPresentationDriver::default();
    let now = Instant::now();
    let ids = [WindowId::PRIMARY, WindowId::new(42)];
    let instance = noop_instance();
    for (i, id) in ids.into_iter().enumerate() {
        handles
            .insert(
                id,
                WindowHandleProvider::new(Arc::new(NoopWindow(i as u32 + 1))),
            )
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
            let surface = DesktopSurface::new(&instance, &handles, id).unwrap();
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
        handles.suspend_surfaces(Some(machine));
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
        handles.resume_surfaces().unwrap();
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

#[test]
fn suspend_reclaims_the_in_flight_renderer_and_clears_pending_frame_state() {
    let mut runtime = desktop_runtime(None, false);
    let handles = runtime.world().resource::<BackendWindowHandles>().clone();
    let mut renderer = test_renderer();
    let window = Window::new("worker", WindowResolution::new(16, 16));
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_window(&window, true);
    let frame = builder.build().unwrap();
    let view = test_attachment(&renderer);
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
    let mut worker = crate::pipelined::PipelinedRenderWorker::new().unwrap();
    let (done, completion) = std::sync::mpsc::channel();
    assert!(
        worker
            .submit_with_present(renderer, job, move |_, _| {
                done.send(()).unwrap();
                vec![]
            })
            .unwrap()
            .is_none()
    );
    let mut driver = DesktopPresentationDriver {
        worker: Some(worker),
        pending: Some(DrawState {
            frame,
            index: 1,
            eligible: Default::default(),
            images: Default::default(),
            image_packets: Default::default(),
            configured: vec![],
            invalidated: vec![],
            detached: vec![],
            busy: vec![],
            acquire_called: true,
        }),
        ..Default::default()
    };
    assert_eq!(driver.in_flight_depth(), 1);
    handles.suspend_surfaces(runtime.world().get_resource());
    runtime.suspend_simulation().unwrap();
    driver
        .suspend(&mut runtime, &handles, Instant::now())
        .unwrap();
    completion.try_recv().unwrap();
    assert_eq!(driver.in_flight_depth(), 0);
    assert!(driver.worker_thread_id().is_none());
    assert!(driver.pending.is_none());
    assert_eq!(
        driver
            .renderer
            .as_ref()
            .unwrap()
            .effective_memory_pressure(),
        Critical
    );
    handles.verify_suspended().unwrap();
}

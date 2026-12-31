use super::*;
use crate::{
    LifecycleStateMachine, MemoryPressureLevel::*, PlatformServiceState, backend::WindowTargetError,
};

struct WorkerDriver {
    worker: Option<std::thread::JoinHandle<Vec<WindowSurfaceHandleSource>>>,
    calls: Rc<Cell<usize>>,
    fail: bool,
}
impl WinitPresentationDriver for WorkerDriver {
    fn maintain(
        &mut self,
        _: &mut RuntimeInstance,
        _: &BackendWindowHandles,
        _: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        Ok(Default::default())
    }
    fn suspend(
        &mut self,
        _: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        _: Instant,
    ) -> Result<(), AppRunError> {
        self.calls.set(self.calls.get() + 1);
        assert!(matches!(
            handles.verify_suspended(),
            Err(WindowTargetError::SurfaceOwnerStillActive { .. })
        ));
        drop(self.worker.take().unwrap().join().unwrap());
        handles.verify_suspended().unwrap();
        // Exercise the interval after the release audit but before the OS callback returns.
        let clone = handles.clone();
        std::thread::spawn(move || {
            let id = WindowId::PRIMARY;
            clone.set_surface_available(id, true);
            assert!(!clone.can_attach_surface(id));
            assert!(clone.acquire_surface(id).is_err());
            let mut second_runner =
                crate::backend::NativeSurfaceAuthority::for_runner(clone.clone());
            second_runner.suspend_surfaces(None);
            assert_eq!(
                second_runner.resume_surfaces(),
                Err(WindowTargetError::SuspendedByAnotherRunner)
            );
            clone.verify_suspended().unwrap();
        })
        .join()
        .unwrap();
        if self.fail {
            return Err(AppRunError::runner("suspend failed after worker drain"));
        }
        Ok(())
    }
    fn retire(
        &mut self,
        _: &mut RuntimeInstance,
        _: &BackendWindowHandles,
        _: &[WindowId],
        _: Instant,
    ) -> Result<bool, AppRunError> {
        Ok(self.worker.is_none())
    }
}

#[test]
fn suspend_fences_all_bindings_and_waits_for_worker_even_for_a_detached_sibling() {
    let mut app = platform_app(start_runtime(window_app()));
    let handles = app.backend_windows.clone();
    let primary = WindowId::PRIMARY;
    let sibling = WindowId::new(22);
    register_test_provider(&handles, primary);
    register_test_provider(&handles, sibling);
    app.owned_window_ids.insert(primary);
    let calls = Rc::new(Cell::new(0));
    let mut previous = 0;
    for cycle in 1..=8 {
        let (source, lease) = handles.acquire_surface(primary).unwrap().into_parts();
        assert!(lease.surface_generation() > previous);
        previous = lease.surface_generation();
        let surface = lease.ready().unwrap().stamp;
        let epoch = NonZeroU64::MIN;
        let permit = lease.acquire_permit(surface, epoch).unwrap();
        let stamp = WindowPresentationStamp {
            surface,
            gpu_epoch: epoch,
            frame_index: 1,
            presentation_sequence: 1,
            external_texture_revision: None,
        };
        let (second, other) = handles.acquire_surface(sibling).unwrap().into_parts();
        handles.detach_surface(sibling).unwrap();
        let worker = std::thread::spawn(move || vec![source, second]);
        app.presentation = Box::new(WorkerDriver {
            worker: Some(worker),
            calls: calls.clone(),
            fail: false,
        });
        app.suspend_native(Instant::now()).unwrap();
        app.suspend_native(Instant::now()).unwrap();
        assert_eq!(calls.get(), cycle);
        handles.verify_suspended().unwrap();
        assert!(handles.acquire_surface(primary).is_err());
        assert!(lease.consume_permit(permit, epoch, stamp).is_none());
        assert!(lease.ready().is_none());
        other.confirm_owner_dropped().unwrap();
        assert!(handles.surface_lifecycle(primary).unwrap().stamp.binding > surface.binding);
        app.set_native_resumed(true);
        app.set_native_resumed(true);
        assert_eq!(
            app.runtime.resume_simulation_report().resume_serial,
            cycle as u64
        );
        assert!(handles.can_attach_surface(primary));
        assert!(!handles.can_attach_surface(sibling));
        assert!(lease.consume_permit(permit, epoch, stamp).is_none());
        handles
            .reattach_surface(
                sibling,
                WindowHandleProvider::new(Arc::new(TestWindowSource(Arc::default()))),
                WindowResolution::default(),
            )
            .unwrap();
    }
    app.begin_shutdown_transition(Instant::now());
    handles.mark_native_destroyed(primary).unwrap();
    finish_unit_app(app);
}

#[test]
fn suspend_failure_does_not_skip_the_worker_barrier_or_reopen_admission() {
    let mut app = platform_app(start_runtime(window_app()));
    let handles = app.backend_windows.clone();
    let id = WindowId::PRIMARY;
    register_test_provider(&handles, id);
    let (source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    app.presentation = Box::new(WorkerDriver {
        worker: Some(std::thread::spawn(move || vec![source])),
        calls: Rc::default(),
        fail: true,
    });
    app.set_native_resumed(false);
    assert!(
        app.failure()
            .unwrap()
            .to_string()
            .contains("suspend failed after worker drain")
    );
    lease.confirm_owner_dropped().unwrap();
    handles.verify_suspended().unwrap();
    assert!(!app.native_resumed);
    finish_unit_app(app);
}

#[test]
fn suspend_audit_rejects_a_false_ack_and_drops_failed_driver_before_returning() {
    let mut app = platform_app(start_runtime(window_app()));
    let handles = app.backend_windows.clone();
    let id = WindowId::PRIMARY;
    let mut driver = TestPresentation::new(handles.clone());
    driver.add_surface(id, register_test_provider(&handles, id));
    app.presentation = Box::new(driver);
    let error = app.suspend_native(Instant::now()).unwrap_err();
    assert!(error.to_string().contains("active native surface owner"));
    handles.verify_suspended().unwrap();
    assert!(!handles.can_attach_surface(id));
    finish_unit_app(app);
}

#[test]
fn ungraded_warnings_escalate_in_real_time_and_clear_in_arrival_order() {
    for bridge in [false, true] {
        let mut app = window_app();
        if bridge {
            app.init_resource::<nara_app::PlatformLifecycleBridge>()
                .unwrap();
        }
        let now = Instant::now();
        let send = |app: &mut App, elapsed| {
            crate::platform_services::native_memory_warning(app.world_mut().unwrap(), now + elapsed)
                .unwrap()
        };
        let check = |app: &mut App, expected| {
            app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(
                app.world()
                    .resource::<PlatformServiceState>()
                    .memory_pressure,
                expected
            );
            assert_eq!(
                app.world()
                    .resource::<LifecycleStateMachine>()
                    .cache_trims_since(0)
                    .1,
                Some(expected)
            );
        };
        let pulse = |app: &mut App, elapsed, expected| {
            send(app, elapsed);
            check(app, expected);
        };
        let seconds = Duration::from_secs;
        pulse(&mut app, Duration::ZERO, Warning);
        pulse(&mut app, seconds(5), Critical);
        pulse(&mut app, seconds(10), Critical);
        pulse(&mut app, seconds(14), Critical);
        for gap in [seconds(5) + Duration::from_nanos(1), seconds(6)] {
            crate::push_memory_warning(app.world_mut().unwrap(), Normal).unwrap();
            check(&mut app, Normal);
            pulse(&mut app, Duration::ZERO, Warning);
            pulse(&mut app, gap, Warning);
        }
        use crate::PlatformLifecycleEvent::*;
        crate::push_platform_lifecycle_event(app.world_mut().unwrap(), EnteringBackground).unwrap();
        check(&mut app, Critical);
        crate::push_platform_lifecycle_event(app.world_mut().unwrap(), EnteringForeground).unwrap();
        check(&mut app, Normal);
        let cursor = app
            .world()
            .resource::<LifecycleStateMachine>()
            .cache_trims_since(0)
            .0;
        for event in [Suspended, Suspended, Resumed, Resumed] {
            crate::push_platform_lifecycle_event(app.world_mut().unwrap(), event).unwrap();
        }
        check(&mut app, Normal);
        assert_eq!(
            app.world()
                .resource::<LifecycleStateMachine>()
                .cache_trims_since(cursor),
            (cursor + 2, Some(Normal), Critical)
        );
        pulse(&mut app, seconds(7), Warning);
        crate::push_platform_lifecycle_event(app.world_mut().unwrap(), Suspended).unwrap();
        check(&mut app, Critical);
        pulse(&mut app, seconds(8), Critical);
        crate::push_platform_lifecycle_event(app.world_mut().unwrap(), Resumed).unwrap();
        check(&mut app, Normal);
        pulse(&mut app, seconds(9), Warning);
        crate::push_memory_warning(app.world_mut().unwrap(), Normal).unwrap();
        check(&mut app, Normal);
    }
}

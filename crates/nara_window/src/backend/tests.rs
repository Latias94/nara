use super::*;

#[test]
fn poisoned_native_locks_close_admission_but_preserve_lease_teardown() {
    for registry in [true, false] {
        let id = WindowId::PRIMARY;
        let handles = BackendWindowHandles::default();
        handles
            .insert(id, crate::runtime::tests::provider())
            .unwrap();
        let (source, lease) = handles.acquire_surface(id).unwrap().into_parts();
        assert!(lease.can_acquire_frame());
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if registry {
                    let _guard = handles.lock();
                    panic!("registry failure");
                }
                let _guard = lease.lock_operations();
                panic!("native operation failure");
            }))
            .is_err()
        );
        assert!(!lease.can_acquire_frame());
        assert!(!handles.is_surface_target_active(id));
        if registry {
            assert_eq!(
                handles.snapshot(id).unwrap().fault,
                Some(WindowTargetFault::RegistryPoisoned)
            );
        }
        drop(source);
        drop(lease);
        assert!(!handles.snapshot(id).unwrap().surface_active);
        assert!(handles.acquire_surface(id).is_err());
    }
}

#[cfg(test)]
fn poison_operations(lease: &WindowSurfaceLease) {
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _operation = lease.lock_operations();
            panic!("native operation failure");
        }))
        .is_err()
    );
}

#[test]
fn operations_poison_after_physical_handoff_blocks_lifecycle_confirmation() {
    use crate::{LifecycleEvent, LifecycleStateMachine, WindowPlugin, sync_window_lifecycle};
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let (_source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    let mut app = nara_app::App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(handles.clone());
    sync_window_lifecycle(world, id).unwrap();
    let machine = world.resource::<LifecycleStateMachine>();
    let surface = lease.ready().unwrap().stamp;
    let epoch = std::num::NonZeroU64::MIN;
    machine
        .record(LifecycleEvent::DeviceAvailable { epoch })
        .unwrap();
    machine
        .record(LifecycleEvent::SurfaceBound { stamp: surface })
        .unwrap();
    let signal = Arc::new(AtomicBool::new(false));
    let operation = lease.lock_operations();
    let permit = lease.acquire_permit(surface, epoch).unwrap();
    let stamp = WindowPresentationStamp {
        surface,
        gpu_epoch: epoch,
        frame_index: 1,
        presentation_sequence: permit.acquisition_serial().get(),
        external_texture_revision: None,
    };
    let receipt = lease.consume_permit(permit, epoch, stamp).unwrap();
    assert!(lease.confirm_presented(receipt, &signal));
    drop(operation);
    assert_eq!(handles.current_presentation(id), Some(stamp));
    poison_operations(&lease);
    assert_eq!(handles.current_presentation(id), None);
    assert!(!handles.confirm_lifecycle(machine, permit, stamp).unwrap());
    assert_eq!(machine.window(id).unwrap().last_presented, None);
}

#[test]
fn poisoned_operations_reject_reattachment_without_side_effects() {
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let (source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    poison_operations(&lease);
    handles.detach_surface(id).unwrap();
    drop((source, lease));
    handles.take_surface_events();
    let before = handles.surface_lifecycle(id).unwrap();
    assert_eq!(
        handles.reattach_surface(
            id,
            crate::runtime::tests::provider(),
            WindowResolution::new(640, 480)
        ),
        Err(WindowTargetError::SurfaceUnavailable { window_id: id })
    );
    assert_eq!(handles.surface_lifecycle(id).unwrap(), before);
    assert!(!handles.snapshot(id).unwrap().provider_present);
    assert!(handles.take_surface_events().is_empty());
}

#[test]
fn destruction_snapshot_allows_iterator_to_release_surface() {
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let (source, _lease) = handles.acquire_surface(id).unwrap().into_parts();
    let mut source = Some(source);
    let ids = std::iter::once_with(|| {
        assert!(handles.registry.try_lock().is_ok());
        drop(source.take());
        id
    });
    assert!(!handles.all_native_destroyed(ids).unwrap());
    assert!(!handles.snapshot(id).unwrap().surface_active);
}

#[test]
fn destruction_iterator_panic_leaves_registry_available() {
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handles.all_native_destroyed(std::iter::once_with(|| panic!("iterator failure")))
        }))
        .is_err()
    );
    assert!(handles.can_attach_surface(id));
    assert_eq!(handles.snapshot(id).unwrap().fault, None);
}

#[test]
fn invalid_logical_extent_cannot_commit_a_provider_or_events() {
    let id = WindowId::PRIMARY;
    let provider = crate::runtime::tests::provider;
    let handles = BackendWindowHandles::default();
    let invalid = WindowResolution::new(640, 480).with_scale_factor(f64::MIN_POSITIVE);
    let error = WindowTargetError::InvalidViewport {
        window_id: id,
        error: crate::ViewportMetricsError::InvalidRect,
    };
    assert_eq!(
        handles.insert_with_resolution(id, provider(), invalid),
        Err(error)
    );
    assert!(!handles.is_registered(id));
    handles.insert(id, provider()).unwrap();
    handles.detach_surface(id).unwrap();
    handles.take_surface_events();
    let before = handles.surface_lifecycle(id);
    assert_eq!(
        handles.reattach_surface(id, provider(), invalid),
        Err(error)
    );
    assert_eq!(handles.surface_lifecycle(id), before);
    assert!(!handles.snapshot(id).unwrap().provider_present);
    assert!(handles.take_surface_events().is_empty());
    handles
        .reattach_surface(id, provider(), WindowResolution::default())
        .unwrap();
    assert!(handles.can_attach_surface(id));
}

#[test]
fn suspension_fences_handoff_before_waiting_for_operation_lock() {
    let id = WindowId::PRIMARY;
    let mut authority = NativeSurfaceAuthority::default();
    let handles = authority.handles().clone();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let (_source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    let _operation = lease.lock_operations();
    let surface = lease.ready().unwrap().stamp;
    let gpu_epoch = std::num::NonZeroU64::MIN;
    let permit = lease.acquire_permit(surface, gpu_epoch).unwrap();
    let stamp = WindowPresentationStamp {
        surface,
        gpu_epoch,
        frame_index: 1,
        presentation_sequence: 1,
        external_texture_revision: None,
    };
    let receipt = lease.consume_permit(permit, gpu_epoch, stamp).unwrap();
    let next = WindowPresentationStamp {
        presentation_sequence: 2,
        ..stamp
    };
    assert!(lease.admits_presentation(next));
    let (done, finished) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        authority.suspend_surfaces(None);
        done.send(()).unwrap();
    });
    let timeout = std::time::Duration::from_secs(5);
    let deadline = std::time::Instant::now() + timeout;
    // A regression holding the registry while waiting for the operation must
    // time out here instead of deadlocking the thread that owns the guard.
    while !handles
        .registry
        .try_lock()
        .is_ok_and(|registry| registry.suspensions != 0)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "admission stayed open"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        finished.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    assert!(!lease.admits_presentation(next));
    assert!(!lease.confirm_presented(receipt, &Arc::default()));
    assert!(handles.lock().entries[&id].presented.is_none());
    drop(_operation);
    finished.recv_timeout(timeout).unwrap();
    worker.join().unwrap();
}

#[test]
fn withdrawn_handoff_still_orders_the_first_redraw_on_a_replacement_surface() {
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    let provider = crate::runtime::tests::provider;
    handles.insert(id, provider()).unwrap();
    let (source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    let surface = lease.ready().unwrap().stamp;
    let gpu_epoch = std::num::NonZeroU64::MIN;
    let stamp = WindowPresentationStamp {
        surface,
        gpu_epoch,
        frame_index: 8,
        presentation_sequence: 12,
        external_texture_revision: None,
    };
    {
        let _guard = lease.lock_operations();
        let permit = lease.acquire_permit(surface, gpu_epoch).unwrap();
        let receipt = lease.consume_permit(permit, gpu_epoch, stamp).unwrap();
        assert!(!lease.confirm_presented(receipt, &Arc::new(AtomicBool::new(true))));
    }
    drop(source);
    handles.detach_surface(id).unwrap();
    handles
        .reattach_surface(id, provider(), WindowResolution::default())
        .unwrap();
    let (_source, fresh) = handles.acquire_surface(id).unwrap().into_parts();
    let replay = WindowPresentationStamp {
        surface: fresh.ready().unwrap().stamp,
        ..stamp
    };
    assert!(!fresh.admits_presentation(replay));
    let redraw = WindowPresentationStamp {
        presentation_sequence: fresh.next_presentation_sequence(),
        ..replay
    };
    assert_eq!(redraw.presentation_sequence, 13);
    let signal = Arc::new(AtomicBool::new(false));
    assert!(fresh.publish_presented(redraw, &signal));
    assert_eq!(handles.current_presentation(id), Some(redraw));
}

#[test]
fn debug_writer_can_reenter_the_registry() {
    use std::fmt::Write;
    struct Writer(BackendWindowHandles);
    impl Write for Writer {
        fn write_str(&mut self, _: &str) -> fmt::Result {
            assert!(self.0.registry.try_lock().is_ok());
            assert!(self.0.is_registered(WindowId::PRIMARY));
            Ok(())
        }
    }
    let handles = BackendWindowHandles::default();
    handles
        .insert(WindowId::PRIMARY, crate::runtime::tests::provider())
        .unwrap();
    write!(Writer(handles.clone()), "{handles:?}").unwrap();
}

#[test]
fn published_stamp_cannot_be_paired_with_a_later_permit() {
    use crate::{LifecycleEvent, LifecycleStateMachine, WindowPlugin, sync_window_lifecycle};
    let id = WindowId::PRIMARY;
    let mut app = nara_app::App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let world = app.world_mut().unwrap();
    let handles = world.resource::<BackendWindowHandles>().clone();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let (_source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    sync_window_lifecycle(world, id).unwrap();
    let machine = world.resource::<LifecycleStateMachine>();
    let surface = lease.ready().unwrap().stamp;
    let epoch = std::num::NonZeroU64::MIN;
    machine
        .record(LifecycleEvent::DeviceAvailable { epoch })
        .unwrap();
    machine
        .record(LifecycleEvent::SurfaceBound { stamp: surface })
        .unwrap();
    let signal = Arc::default();
    let _operation = lease.lock_operations();
    let a = WindowPresentationStamp {
        surface,
        gpu_epoch: epoch,
        frame_index: 1,
        presentation_sequence: 1,
        external_texture_revision: None,
    };
    let permit_a = lease.acquire_permit(surface, epoch).unwrap();
    let receipt = lease.consume_permit(permit_a, epoch, a).unwrap();
    assert!(lease.confirm_presented(receipt, &signal));
    let permit_b = lease.acquire_permit(surface, epoch).unwrap();
    let b = WindowPresentationStamp {
        frame_index: 2,
        ..a
    };
    let receipt = lease.consume_permit(permit_b, epoch, b).unwrap();
    assert!(!handles.confirm_lifecycle(machine, permit_b, a).unwrap());
    assert_eq!(machine.window(id).unwrap().last_presented, None);
    assert!(lease.confirm_presented(receipt, &signal));
    assert!(handles.confirm_lifecycle(machine, permit_b, b).unwrap());
}

#[test]
fn suspension_preserves_both_presentation_floors() {
    use crate::{
        LifecycleEvent, LifecycleStateMachine, PresentationRejection, WindowPlugin,
        sync_window_lifecycle,
    };
    let id = WindowId::PRIMARY;
    let mut authority = NativeSurfaceAuthority::default();
    let handles = authority.handles().clone();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let mut app = nara_app::App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(handles.clone());
    sync_window_lifecycle(world, id).unwrap();
    let mut machine = world.resource_mut::<LifecycleStateMachine>();
    let epoch = std::num::NonZeroU64::MIN;
    machine
        .record(LifecycleEvent::DeviceAvailable { epoch })
        .unwrap();
    {
        let (_source, lease) = handles.acquire_surface(id).unwrap().into_parts();
        let surface = lease.ready().unwrap().stamp;
        machine
            .record(LifecycleEvent::SurfaceBound { stamp: surface })
            .unwrap();
        let stamp = WindowPresentationStamp {
            surface,
            gpu_epoch: epoch,
            frame_index: 8,
            presentation_sequence: 1,
            external_texture_revision: None,
        };
        let signal = Arc::default();
        {
            let _guard = lease.lock_operations();
            let permit = lease.acquire_permit(surface, epoch).unwrap();
            let receipt = lease.consume_permit(permit, epoch, stamp).unwrap();
            assert!(lease.confirm_presented(receipt, &signal));
            assert!(handles.confirm_lifecycle(&machine, permit, stamp).unwrap());
        }
        authority.suspend_surfaces(Some(&machine));
    }
    authority.resume_surfaces().unwrap();
    let (_source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    let surface = lease.ready().unwrap().stamp;
    machine
        .record(LifecycleEvent::SurfaceBound { stamp: surface })
        .unwrap();
    let old = WindowPresentationStamp {
        surface,
        gpu_epoch: epoch,
        frame_index: 7,
        presentation_sequence: 2,
        external_texture_revision: None,
    };
    assert!(!lease.publish_presented(old, &Arc::default()));
    let permit = machine.acquire(id).unwrap();
    assert_eq!(
        machine.present(permit, old),
        Err(PresentationRejection::Order)
    );
    assert!(machine.discard(permit));
}

#[test]
fn withdrawn_penultimate_sequence_allows_max_then_a_new_frame() {
    let id = WindowId::PRIMARY;
    let handles = BackendWindowHandles::default();
    handles
        .insert(id, crate::runtime::tests::provider())
        .unwrap();
    let gpu_epoch = std::num::NonZeroU64::MIN;
    let (_source, lease) = handles.acquire_surface(id).unwrap().into_parts();
    let stamp = WindowPresentationStamp {
        surface: lease.ready().unwrap().stamp,
        gpu_epoch,
        frame_index: 8,
        presentation_sequence: u64::MAX - 1,
        external_texture_revision: None,
    };
    assert!(!lease.publish_presented(stamp, &Arc::new(AtomicBool::new(true))));
    drop(_source);
    let (_source, fresh) = handles.acquire_surface(id).unwrap().into_parts();
    let last = WindowPresentationStamp {
        surface: fresh.ready().unwrap().stamp,
        presentation_sequence: fresh.next_presentation_sequence(),
        ..stamp
    };
    assert_eq!(last.presentation_sequence, u64::MAX);
    assert!(fresh.publish_presented(last, &Arc::default()));
    let wrapped = WindowPresentationStamp {
        presentation_sequence: fresh.next_presentation_sequence(),
        ..last
    };
    assert_eq!(wrapped.presentation_sequence, 1);
    assert!(!fresh.admits_presentation(wrapped));
    assert!(fresh.publish_presented(
        WindowPresentationStamp {
            frame_index: 9,
            ..wrapped
        },
        &Arc::default()
    ));
}

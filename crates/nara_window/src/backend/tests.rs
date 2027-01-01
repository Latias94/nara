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
    let handles = BackendWindowHandles::default();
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
    // The runner has closed admission and is waiting for this operation to finish.
    handles.lock().suspensions = 1;
    assert!(!lease.admits_presentation(next));
    assert!(!lease.confirm_presented(receipt, &Arc::default()));
    assert!(handles.lock().entries[&id].presented.is_none());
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

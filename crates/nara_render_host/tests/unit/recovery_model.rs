//! Deterministic owner interleavings. No adapter or native event loop required.
use super::*;
use nara_render_core::gpu::DeviceLifecycle;
use nara_window::{
    KeyboardOcclusionMode, PresentationOwner, PresentationPermit, WindowLogicalRect,
    WindowResolution,
    backend::{WindowHandleProvider, WindowSurfaceHandleSource},
};
use std::sync::{Arc, atomic::AtomicBool};
const ID: WindowId = WindowId::PRIMARY;
struct Native;
impl wgpu::rwh::HasWindowHandle for Native {
    fn window_handle(&self) -> Result<wgpu::rwh::WindowHandle<'_>, wgpu::rwh::HandleError> {
        Err(wgpu::rwh::HandleError::NotSupported)
    }
}
impl wgpu::rwh::HasDisplayHandle for Native {
    fn display_handle(&self) -> Result<wgpu::rwh::DisplayHandle<'_>, wgpu::rwh::HandleError> {
        Err(wgpu::rwh::HandleError::NotSupported)
    }
}
fn setup() -> (
    BackendWindowHandles,
    WindowSurfaceHandleSource,
    WindowSurfaceLease,
    GpuEpoch,
) {
    let handles = BackendWindowHandles::default();
    handles
        .insert_with_resolution(
            ID,
            WindowHandleProvider::new(Arc::new(Native)),
            WindowResolution::new(800, 600),
        )
        .unwrap();
    let (source, lease) = handles.acquire_surface(ID).unwrap().into_parts();
    (
        handles,
        source,
        lease,
        DeviceLifecycle::default().begin_request().unwrap(),
    )
}
fn stamp(p: PresentationPermit) -> WindowPresentationStamp {
    WindowPresentationStamp {
        surface: p.surface(),
        gpu_epoch: p.gpu_epoch(),
        frame_index: 1,
        presentation_sequence: p.acquisition_serial().get(),
        external_texture_revision: None,
    }
}
#[test]
fn viewport_only_updates_reject_in_flight_frames_with_zero_reconfigures() {
    let (handles, _source, lease, epoch) = setup();
    let first = lease.ready().unwrap();
    let config = ConfiguredSurface {
        latency: 2,
        binding: first.stamp.binding,
        epoch,
        extent: Extent2d {
            width: 800,
            height: 600,
        },
        requested: PresentMode::Fifo,
        format: wgpu::TextureFormat::Bgra8UnormSrgb,
        present_mode: wgpu::PresentMode::Fifo,
    };
    let mut m = handles.viewport_metrics(ID).unwrap();
    let mut reconfigures = 0;
    for i in 0..3 {
        let before = lease.ready().unwrap();
        let p = lease.acquire_permit(before.stamp, epoch.nonzero()).unwrap();
        match i {
            0 => m.visible_rect.min[1] = 8.,
            1 => m.resolution.safe_area_insets.top = 24.,
            _ => {
                m = m.with_keyboard(
                    KeyboardOcclusionMode::Overlay,
                    Some(WindowLogicalRect::new([0., 400.], [800., 600.]).unwrap()),
                )
            }
        }
        assert!(handles.update_viewport(ID, m).unwrap());
        let current = lease.ready().unwrap();
        assert!(current.stamp.geometry > before.stamp.geometry);
        reconfigures += usize::from(!config.reusable(&current, epoch, PresentMode::Fifo, 2));
        assert!(lease.consume_permit(p, epoch.nonzero(), stamp(p)).is_none());
        assert_eq!(handles.current_presentation(ID), None);
    }
    assert_eq!(reconfigures, 0);
    assert!(!config.reusable(&first, epoch, PresentMode::Immediate, 2));
    assert!(!config.reusable(&first, epoch, PresentMode::Fifo, 1));
    assert!(!config.matches(
        &lease.ready().unwrap(),
        DeviceLifecycle::default().begin_request().unwrap()
    ));
    handles
        .update_geometry(ID, WindowResolution::new(900, 600))
        .unwrap();
    assert!(!config.matches(&lease.ready().unwrap(), epoch));
}
#[test]
fn owner_admits_one_handoff_and_only_confirmation_publishes() {
    let (handles, _source, lease, epoch) = setup();
    let epoch = epoch.nonzero();
    let surface = lease.ready().unwrap().stamp;
    let signal = Arc::new(AtomicBool::new(false));
    let _lock = lease.lock_operations();
    let p = lease.acquire_permit(surface, epoch).unwrap();
    assert!(lease.acquire_permit(surface, epoch).is_none());
    assert!(lease.discard_permit(p));
    assert!(!lease.discard_permit(p));
    let next = lease.acquire_permit(surface, epoch).unwrap();
    let forged = PresentationOwner::default()
        .acquire(next.window_generation(), surface, epoch)
        .unwrap();
    for stale in [p, forged] {
        assert!(lease.consume_permit(stale, epoch, stamp(stale)).is_none());
    }
    let other = DeviceLifecycle::default().begin_request().unwrap();
    assert!(
        lease
            .consume_permit(next, other.nonzero(), stamp(next))
            .is_none()
    );
    let mut altered = stamp(next);
    altered.external_texture_revision = Some(42);
    assert!(lease.consume_permit(next, epoch, altered).is_none());
    let receipt = lease.consume_permit(next, epoch, stamp(next)).unwrap();
    assert_eq!(handles.current_presentation(ID), None);
    assert!(lease.consume_permit(next, epoch, stamp(next)).is_none());
    assert!(lease.confirm_presented(receipt, &signal));
    assert_eq!(handles.current_presentation(ID), Some(stamp(next)));
    signal.store(true, std::sync::atomic::Ordering::Release);
    assert_eq!(handles.current_presentation(ID), None);
}
#[test]
fn close_or_suspend_between_acquire_and_handoff_fences_submission() {
    for close in [true, false] {
        let (handles, _source, lease, epoch) = setup();
        let epoch = epoch.nonzero();
        let first = lease.ready().unwrap().stamp;
        let p = lease.acquire_permit(first, epoch).unwrap();
        if close {
            handles.request_retirement(ID).unwrap();
        } else {
            handles.set_surface_available(ID, false);
        }
        let _lock = lease.lock_operations();
        assert!(lease.consume_permit(p, epoch, stamp(p)).is_none());
        assert!(lease.acquire_permit(first, epoch).is_none());
        assert_eq!(handles.current_presentation(ID), None);
    }
}
#[test]
fn close_after_handoff_before_publication_rejects_receipt() {
    let (handles, _source, lease, epoch) = setup();
    let epoch = epoch.nonzero();
    let p = lease
        .acquire_permit(lease.ready().unwrap().stamp, epoch)
        .unwrap();
    let receipt = lease.consume_permit(p, epoch, stamp(p)).unwrap();
    handles.request_retirement(ID).unwrap();
    assert!(!lease.confirm_presented(receipt, &Arc::new(AtomicBool::new(false))));
    assert_eq!(handles.current_presentation(ID), None);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_boundary_invokes_external_handoff_once_and_fences_close() {
    let (handles, _source, lease, _) = setup();
    let context = crate::test_support::gpu::isolated_gpu(None, Default::default());
    let epoch = context.epoch().nonzero();
    let surface = lease.ready().unwrap().stamp;
    let p = lease.acquire_for_revision(surface, epoch, Some(9)).unwrap();
    let mut s = stamp(p);
    let mut calls = 0;
    let mut submit = |permit, stamp| {
        context
            .present_with(&lease, permit, stamp, |_| calls += 1)
            .unwrap()
    };
    assert!(!submit(p, s));
    s.external_texture_revision = Some(9);
    assert!(submit(p, s));
    assert_eq!(handles.current_presentation(ID), Some(s));
    assert!(!submit(p, s));
    let pending = lease.acquire_permit(surface, epoch).unwrap();
    handles.request_retirement(ID).unwrap();
    assert!(!submit(pending, stamp(pending)));
    assert_eq!(calls, 1);
    assert_eq!(handles.current_presentation(ID), None);
}

#[test]
fn native_receipt_and_reducer_share_the_same_acquisition() {
    use nara_window::{
        LifecycleEvent as Event, LifecycleStateMachine, WindowPlugin, sync_window_lifecycle,
    };
    let (handles, _source, lease, epoch) = setup();
    let mut app = nara_app::App::new();
    app.add_plugin(WindowPlugin::default()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(handles.clone());
    sync_window_lifecycle(world, ID).unwrap();
    let machine = world.resource::<LifecycleStateMachine>();
    let surface = lease.ready().unwrap().stamp;
    machine
        .record(Event::DeviceAvailable {
            epoch: epoch.nonzero(),
        })
        .unwrap();
    machine
        .record(Event::SurfaceBound { stamp: surface })
        .unwrap();
    let permit = lease.acquire_permit(surface, epoch.nonzero()).unwrap();
    let frame = stamp(permit);
    let signal = Arc::new(AtomicBool::new(false));
    let receipt = {
        let _op = lease.lock_operations();
        lease
            .consume_permit(permit, epoch.nonzero(), frame)
            .unwrap()
    };
    assert!(!handles.confirm_lifecycle(machine, permit, frame).unwrap());
    assert!(lease.confirm_presented(receipt, &signal));
    assert!(handles.confirm_lifecycle(machine, permit, frame).unwrap());
    assert!(!handles.confirm_lifecycle(machine, permit, frame).unwrap());
    assert_eq!(machine.window(ID).unwrap().last_presented, Some(frame));
    for occluded in [true, false] {
        nara_window::push_window_event(
            world,
            nara_window::WindowEvent::Occluded {
                window_id: ID,
                occluded,
            },
        );
        let machine = world.resource::<LifecycleStateMachine>();
        assert_eq!(machine.window(ID).unwrap().last_presented, None);
        assert_eq!(machine.can_acquire(ID), !occluded);
        assert_eq!(
            machine.snapshot(Some(ID)).geometry_revision,
            Some(handles.viewport_metrics(ID).unwrap().geometry_revision)
        );
    }
}

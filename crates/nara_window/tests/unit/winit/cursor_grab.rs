use nara_app::{App, RuntimeInstance};

use super::*;
use crate::{
    WindowPlugin,
    winit::{
        DEFAULT_NATIVE_RETIREMENT_BUDGET, NoPresentationDriver, WinitControlFlow, WinitWindowEvent,
        configured_window_target,
    },
};

fn window_with_grab_request() -> (WinitApp, Entity) {
    let mut app = App::new();
    app.add_plugin(WindowPlugin {
        primary_window: Some(Window::default().with_cursor(CursorOptions::locked_hidden())),
    })
    .unwrap();
    let runtime = RuntimeInstance::start(app).unwrap();
    let (entity, window) = configured_window_target(&runtime).unwrap();
    let controls = NativeWindowControls::new(window, entity, None, 1.0);
    let mut app = WinitApp::new(
        runtime,
        Box::new(NoPresentationDriver),
        WinitControlFlow::Wait,
        DEFAULT_NATIVE_RETIREMENT_BUDGET,
    );
    app.window_controls = Some(controls);
    app.set_native_resumed(true);
    (app, entity)
}

fn sync_requested_grab(
    app: &mut WinitApp,
    try_set: impl FnMut(WinitCursorGrabMode) -> bool,
) -> bool {
    let controls = app.window_controls.as_mut().unwrap();
    let world = app.runtime.world();
    let (entity, _) = controls.window(world).unwrap();
    controls.sync_cursor_grab(cursor_options(world, entity).grab_mode, try_set);
    app.sync_cursor_grab_feedback().unwrap()
}

fn request_grab(app: &mut WinitApp, entity: Entity, mode: CursorGrabMode) {
    app.runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<CursorOptions>(entity).unwrap().grab_mode = mode;
            });
        })
        .unwrap();
}

fn assert_grab(app: &WinitApp, entity: Entity, requested: CursorGrabMode, applied: CursorGrabMode) {
    let world = app.runtime.world();
    assert_eq!(
        world.get::<CursorOptions>(entity).unwrap().grab_mode,
        requested
    );
    assert_eq!(
        world.get::<AppliedCursorGrab>(entity).unwrap().mode(),
        applied
    );
}

#[test]
fn applied_cursor_grab_reports_fallbacks_and_mode_changes() {
    let (mut app, entity) = window_with_grab_request();
    assert_grab(&app, entity, CursorGrabMode::Locked, CursorGrabMode::None);

    let mut attempts = Vec::new();
    app.frame_requested = false;
    assert!(sync_requested_grab(&mut app, |mode| {
        attempts.push(mode);
        mode == WinitCursorGrabMode::Confined
    }));
    assert!(app.frame_requested);
    assert_eq!(
        attempts,
        [WinitCursorGrabMode::Locked, WinitCursorGrabMode::Confined]
    );
    assert_grab(
        &app,
        entity,
        CursorGrabMode::Locked,
        CursorGrabMode::Confined,
    );
    assert!(!sync_requested_grab(&mut app, |_| panic!(
        "unchanged cursor request"
    )));

    request_grab(&mut app, entity, CursorGrabMode::Confined);
    attempts.clear();
    assert!(sync_requested_grab(&mut app, |mode| {
        attempts.push(mode);
        mode == WinitCursorGrabMode::Locked
    }));
    assert_eq!(
        attempts,
        [WinitCursorGrabMode::Confined, WinitCursorGrabMode::Locked]
    );
    assert_grab(
        &app,
        entity,
        CursorGrabMode::Confined,
        CursorGrabMode::Locked,
    );
}

#[test]
fn denied_grab_leaves_the_waiting_runtime_unlocked() {
    let (mut app, entity) = window_with_grab_request();
    app.frame_requested = false;
    assert!(!sync_requested_grab(&mut app, |_| false));
    assert!(!app.frame_requested);
    assert_grab(&app, entity, CursorGrabMode::Locked, CursorGrabMode::None);
}

#[test]
fn fresh_pointer_lock_requests_wait_for_the_pending_unlock() {
    let mut lock = crate::winit::pointer_lock::PointerLockState::default();
    let old = lock.request(false).unwrap();
    assert_eq!(lock.lock_changed(true, None), (None, false));
    lock.release();
    assert!(lock.begin_unlock(true, None));
    lock.unlock_failed();
    assert!(lock.begin_unlock(true, None));
    assert!(!lock.begin_unlock(true, None));

    assert_eq!(lock.request(true), None);
    assert_eq!(lock.request(false), None);
    assert_eq!(lock.lock_changed(false, None), (None, true));
    let fresh = lock.request(false).unwrap();
    assert_ne!(fresh, old);
    assert_eq!(lock.settled(old, true), None);
    assert_eq!(lock.pending(), Some(fresh));
    assert_eq!(lock.lock_changed(true, None), (None, false));

    lock.release();
    assert!(lock.begin_unlock(true, None));
    assert_eq!(lock.request(true), None);
    lock.release();
    assert_eq!(lock.lock_changed(false, None), (None, false));
}

#[test]
fn failed_mode_change_clears_prior_grab_only_after_an_accepted_release() {
    for release_accepted in [true, false] {
        let (mut app, entity) = window_with_grab_request();
        assert!(sync_requested_grab(&mut app, |_| true));
        request_grab(&mut app, entity, CursorGrabMode::Confined);

        let mut attempts = Vec::new();
        assert_eq!(
            sync_requested_grab(&mut app, |mode| {
                attempts.push(mode);
                mode == WinitCursorGrabMode::None && release_accepted
            }),
            release_accepted,
        );
        assert_eq!(
            attempts,
            [
                WinitCursorGrabMode::Confined,
                WinitCursorGrabMode::Locked,
                WinitCursorGrabMode::None,
            ],
        );
        let applied = if release_accepted {
            CursorGrabMode::None
        } else {
            CursorGrabMode::Locked
        };
        assert_grab(&app, entity, CursorGrabMode::Confined, applied);
    }
}

#[test]
fn rejected_release_can_be_retried_without_a_new_request() {
    let (mut app, entity) = window_with_grab_request();
    assert!(sync_requested_grab(&mut app, |_| true));
    request_grab(&mut app, entity, CursorGrabMode::None);
    assert!(!sync_requested_grab(&mut app, |mode| {
        assert_eq!(mode, WinitCursorGrabMode::None);
        false
    }));
    assert_grab(&app, entity, CursorGrabMode::None, CursorGrabMode::Locked);

    assert!(sync_requested_grab(&mut app, |mode| {
        assert_eq!(mode, WinitCursorGrabMode::None);
        true
    }));
    assert_grab(&app, entity, CursorGrabMode::None, CursorGrabMode::None);
}

#[test]
fn focus_loss_clears_applied_cursor_grab_and_refocus_allows_reapply() {
    let (mut app, entity) = window_with_grab_request();
    assert!(sync_requested_grab(&mut app, |_| true));
    assert_grab(&app, entity, CursorGrabMode::Locked, CursorGrabMode::Locked);

    let id = WindowId::PRIMARY;
    app.handle_mapped_window_event(id, WinitWindowEvent::Focused(false))
        .unwrap();
    assert!(!app.is_window_focused(id));
    assert_grab(&app, entity, CursorGrabMode::Locked, CursorGrabMode::None);

    app.handle_mapped_window_event(id, WinitWindowEvent::Focused(true))
        .unwrap();
    assert!(app.is_window_focused(id));
    assert!(sync_requested_grab(&mut app, |mode| {
        assert_eq!(mode, WinitCursorGrabMode::Locked);
        true
    }));
    assert_grab(&app, entity, CursorGrabMode::Locked, CursorGrabMode::Locked);
}

#[test]
fn a_recovered_window_entity_receives_the_existing_grab() {
    let (mut app, original) = window_with_grab_request();
    assert!(sync_requested_grab(&mut app, |_| true));
    let recovered = app
        .runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<Window>(original).unwrap().id = WindowId::new(2);
                world
                    .spawn(Window::default().with_cursor(CursorOptions::locked_hidden()))
                    .id()
            })
        })
        .unwrap()
        .output;
    assert!(sync_requested_grab(&mut app, |_| panic!(
        "the native window kept its grab"
    )));
    assert_grab(&app, original, CursorGrabMode::Locked, CursorGrabMode::None);
    assert_grab(
        &app,
        recovered,
        CursorGrabMode::Locked,
        CursorGrabMode::Locked,
    );
}

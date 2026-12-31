use super::*;
use crate::WindowSafeAreaInsets;
use crate::backend::{
    WindowPresentationStamp, WindowSurfaceHandleSource, WindowSurfaceLease, WindowTargetFault,
    WindowTargetPhase,
};
use crate::winit::window_controls::ClientResizeTarget;
use nara_app::{
    Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, PluginShutdownContext,
    RealTime, RuntimeCloseContext, RuntimeCloseParticipant, RuntimeCloseParticipantError,
    RuntimeCloseParticipantId, RuntimeCloseProgress,
};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    num::NonZeroU64,
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

mod mobile;
mod polling;

// These sources test registry ordering, not native pump behavior. The separate Windows tests use
// actual windows, the original EventLoop and actual Destroyed delivery.
#[derive(Debug)]
struct TestWindowSource(Arc<Mutex<Vec<&'static str>>>);

impl Drop for TestWindowSource {
    fn drop(&mut self) {
        self.0.lock().unwrap().push("provider");
    }
}

impl HasWindowHandle for TestWindowSource {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        Err(HandleError::NotSupported)
    }
}

impl HasDisplayHandle for TestWindowSource {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Err(HandleError::NotSupported)
    }
}

fn resize_test_app() -> (WinitApp, Entity) {
    resize_test_app_with_resolution(WindowResolution::new(800, 600))
}

#[test]
fn suspension_cancels_pointer_capture_even_when_surface_was_already_detached() {
    use crate::backend::WindowSurfaceState;
    use nara_input::MouseButton;
    use winit::event::{DeviceId, ElementState};

    let mut config = window_app();
    config.add_plugin(InputPlugin).unwrap();
    let mut app = platform_app(start_runtime(config));
    let id = WindowId::PRIMARY;
    app.backend_windows
        .insert(
            id,
            WindowHandleProvider::new(Arc::new(TestWindowSource(Arc::default()))),
        )
        .unwrap();
    app.owned_window_ids.insert(id);
    let surface = app.backend_windows.surface_lifecycle(id).unwrap();
    assert_eq!(surface.state, WindowSurfaceState::SurfaceDetached);
    app.apply_mouse_button(
        id,
        DeviceId::dummy(),
        MouseButton::Left,
        ElementState::Pressed,
    )
    .unwrap();
    assert!(app.window_input_state(id).lifecycle.capture().is_some());
    app.update_suspended_input().unwrap();
    assert_eq!(app.backend_windows.surface_lifecycle(id), Some(surface));
    assert!(app.window_input_state(id).lifecycle.capture().is_none());
    app.begin_shutdown_transition(Instant::now());
    app.backend_windows.mark_native_destroyed(id).unwrap();
    finish_unit_app(app);
}

#[test]
fn native_registration_reports_invalid_safe_area_instead_of_a_duplicate() {
    let (app, _) = resize_test_app();
    let id = WindowId::PRIMARY;
    let resolution = WindowResolution {
        safe_area_insets: WindowSafeAreaInsets {
            left: -1.0,
            ..Default::default()
        },
        ..WindowResolution::default()
    };
    let error = app
        .backend_windows
        .insert_with_resolution(
            id,
            WindowHandleProvider::new(Arc::new(TestWindowSource(Arc::default()))),
            resolution,
        )
        .map_err(super::super::app_events::window_target_registration_error)
        .unwrap_err();
    assert!(error.to_string().contains("invalid safe area insets"));
    finish_unit_app(app);
}

fn resize_test_app_with_resolution(resolution: WindowResolution) -> (WinitApp, Entity) {
    let window = Window::new("resize", resolution);
    let mut app = App::new();
    app.add_plugin(WindowPlugin {
        primary_window: Some(window.clone()),
    })
    .unwrap();
    app.insert_resource(crate::WindowResizeSync::new(&window))
        .unwrap();
    let state = platform_app(start_runtime(app));
    let (entity, _) = configured_window_target(&state.runtime).unwrap();
    state
        .backend_windows
        .insert_with_resolution(
            window.id,
            WindowHandleProvider::new(Arc::new(TestWindowSource(Arc::default()))),
            window.resolution,
        )
        .unwrap();
    (state, entity)
}

fn propose_extent(state: &mut WinitApp, entity: Entity, size: PhysicalSize<u32>) {
    state
        .runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            let mut window = world.get_mut::<Window>(entity).unwrap();
            window.resolution.physical_width = size.width;
            window.resolution.physical_height = size.height;
        })
        .unwrap();
}

fn assert_synced_extent(state: &WinitApp, expected: (u32, u32)) {
    assert_eq!(
        configured_primary_window(&state.runtime)
            .unwrap()
            .resolution
            .physical_extent(),
        expected,
    );
    assert_eq!(
        state
            .backend_windows
            .surface_lifecycle(WindowId::PRIMARY)
            .unwrap()
            .resolution
            .physical_extent(),
        expected,
    );
}

#[test]
fn resize_without_window_messages_leaves_surface_geometry_unchanged() {
    let (mut state, _) = resize_test_app();
    let id = WindowId::PRIMARY;
    let before = state.backend_windows.surface_lifecycle(id).unwrap();
    state
        .runtime
        .apply_command(|world: &mut nara_ecs::World| {
            world.remove_resource::<nara_ecs::Messages<WindowEvent>>();
        })
        .unwrap();
    assert!(
        state
            .publish_window_resize(id, WindowResolution::new(900, 700))
            .is_err()
    );
    assert_eq!(state.backend_windows.surface_lifecycle(id), Some(before));
    assert_synced_extent(&state, (800, 600));
    finish_unit_app(state);
}

#[test]
fn resize_reports_never_echo_or_overwrite_a_newer_app_proposal() {
    let (mut state, entity) = resize_test_app();
    let id = WindowId::PRIMARY;
    let os_size = PhysicalSize::new(900, 600);
    state
        .handle_mapped_window_event(id, WinitWindowEvent::Resized(os_size))
        .unwrap();
    state.run_frame_transition(Duration::ZERO);
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("user resize was echoed")
        })
        .unwrap();

    let requested = PhysicalSize::new(1024, 768);
    let late_report = PhysicalSize::new(960, 640);
    propose_extent(&mut state, entity, requested);
    state
        .handle_mapped_window_event(id, WinitWindowEvent::Resized(late_report))
        .unwrap();
    state.run_frame_transition(Duration::ZERO);
    assert_eq!(
        state
            .backend_windows
            .surface_lifecycle(id)
            .unwrap()
            .resolution,
        WindowResolution::new(960, 640)
    );
    assert_eq!(
        configured_primary_window(&state.runtime)
            .unwrap()
            .resolution,
        WindowResolution::new(1024, 768)
    );
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |size| {
            assert_eq!(size, requested);
            None
        })
        .unwrap();
    assert_eq!(
        configured_primary_window(&state.runtime)
            .unwrap()
            .resolution,
        WindowResolution::new(960, 640)
    );
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("asynchronous request was retried")
        })
        .unwrap();

    state
        .handle_mapped_window_event(id, WinitWindowEvent::Resized(requested))
        .unwrap();
    state.run_frame_transition(Duration::ZERO);
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("resize acknowledgement was echoed")
        })
        .unwrap();
    assert_eq!(
        configured_primary_window(&state.runtime)
            .unwrap()
            .resolution,
        WindowResolution::new(1024, 768)
    );
    finish_unit_app(state);
}

#[test]
fn queued_os_geometry_preserves_an_app_request_in_the_same_frame() {
    let (mut state, entity) = resize_test_app();
    let id = WindowId::PRIMARY;
    let reported = PhysicalSize::new(960, 640);
    let requested = PhysicalSize::new(1024, 768);
    state
        .handle_mapped_window_event(id, WinitWindowEvent::Resized(reported))
        .unwrap();
    propose_extent(&mut state, entity, requested);
    state.run_frame_transition(Duration::ZERO);
    assert_eq!(
        state
            .backend_windows
            .surface_lifecycle(id)
            .unwrap()
            .resolution
            .physical_extent(),
        (reported.width, reported.height),
    );
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |size| {
            assert_eq!(size, requested);
            Some(size)
        })
        .unwrap();
    assert_synced_extent(&state, requested.into());

    state.run_frame_transition(Duration::ZERO);
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("the frame ingress echoed a completed resize")
        })
        .unwrap();
    assert_synced_extent(&state, requested.into());

    // The app can also request exactly the geometry already measured by the OS.
    state
        .handle_mapped_window_event(id, WinitWindowEvent::Resized(reported))
        .unwrap();
    propose_extent(&mut state, entity, reported);
    state.run_frame_transition(Duration::ZERO);
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("the requested size already matched the OS geometry")
        })
        .unwrap();
    assert_synced_extent(&state, reported.into());
    finish_unit_app(state);
}

#[test]
fn immediate_resize_reports_the_actual_size_without_waiting_for_an_os_event() {
    let (mut state, entity) = resize_test_app();
    let id = WindowId::PRIMARY;
    let proposed = PhysicalSize::new(1200, 800);
    let actual = PhysicalSize::new(1000, 700);
    let resolution = WindowResolution::new(actual.width, actual.height);
    propose_extent(&mut state, entity, proposed);
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |size| {
            assert_eq!(size, proposed);
            Some(actual)
        })
        .unwrap();
    assert_eq!(
        state
            .backend_windows
            .surface_lifecycle(id)
            .unwrap()
            .resolution,
        resolution
    );
    assert_eq!(
        configured_primary_window(&state.runtime)
            .unwrap()
            .resolution,
        resolution
    );
    assert_eq!(
        state.runtime.world().resource::<WindowEvents>().as_slice(),
        &[WindowEvent::Resized {
            window_id: id,
            resolution
        }],
    );

    state.run_frame_transition(Duration::ZERO);
    propose_extent(&mut state, entity, proposed);
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |size| {
            assert_eq!(size, proposed);
            Some(actual)
        })
        .unwrap();
    assert_eq!(
        configured_primary_window(&state.runtime)
            .unwrap()
            .resolution,
        resolution
    );
    assert!(
        state
            .runtime
            .world()
            .resource::<WindowEvents>()
            .as_slice()
            .is_empty()
    );
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("rejected proposal was retried")
        })
        .unwrap();

    propose_extent(&mut state, entity, PhysicalSize::new(0, 0));
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("zero-sized proposal reached Winit")
        })
        .unwrap();
    assert_eq!(
        configured_primary_window(&state.runtime)
            .unwrap()
            .resolution,
        resolution
    );
    finish_unit_app(state);
}

#[test]
fn client_resize_defers_during_fullscreen_exit_and_respects_fullscreen_geometry() {
    use ClientResizeTarget::*;

    let (mut state, entity) = resize_test_app();
    let id = WindowId::PRIMARY;
    let fullscreen_size = PhysicalSize::new(1920, 1080);
    let requested = PhysicalSize::new(1280, 720);
    state
        .handle_mapped_window_event(id, WinitWindowEvent::Resized(fullscreen_size))
        .unwrap();
    state.run_frame_transition(Duration::ZERO);
    propose_extent(&mut state, entity, requested);
    state
        .sync_window_size(id, entity, Fullscreen, |_| {
            panic!("fullscreen geometry must come from the display mode")
        })
        .unwrap();
    assert_synced_extent(&state, fullscreen_size.into());
    assert!(!state.frame_requested);

    propose_extent(&mut state, entity, requested);
    state
        .sync_window_size(id, entity, AwaitingWindowed, |_| {
            panic!("the transition still owns the fullscreen size")
        })
        .unwrap();
    assert_synced_extent(&state, fullscreen_size.into());
    assert!(!state.frame_requested);

    let latest_request = PhysicalSize::new(1366, 768);
    propose_extent(&mut state, entity, latest_request);
    state
        .sync_window_size(id, entity, AwaitingWindowed, |_| {
            panic!("the native window is still fullscreen")
        })
        .unwrap();
    assert_synced_extent(&state, fullscreen_size.into());

    let restored = PhysicalSize::new(800, 600);
    state
        .handle_mapped_window_event(id, WinitWindowEvent::Resized(restored))
        .unwrap();
    state.run_frame_transition(Duration::ZERO);
    assert_synced_extent(&state, restored.into());
    state
        .sync_window_size(id, entity, Windowed, |size| {
            assert_eq!(size, latest_request);
            Some(size)
        })
        .unwrap();
    assert_synced_extent(&state, latest_request.into());
    state
        .sync_window_size(id, entity, Windowed, |_| {
            panic!("the deferred proposal was already applied")
        })
        .unwrap();
    finish_unit_app(state);
}

#[test]
fn inset_only_changes_publish_presentable_geometry_even_with_a_deferred_resize() {
    use ClientResizeTarget::*;

    let id = WindowId::PRIMARY;
    let initial = WindowResolution::new(800, 600).with_scale_factor(2.0);
    let insets = WindowSafeAreaInsets::new(10.0, 24.0, 8.0, 3.0).unwrap();
    let expected = initial.with_safe_area_insets(insets);
    let requested = PhysicalSize::new(1280, 720);
    for target in [Windowed, AwaitingWindowed] {
        let (mut state, entity) = resize_test_app_with_resolution(initial);
        state.control_flow = WinitControlFlow::Wait;
        if target == AwaitingWindowed {
            propose_extent(&mut state, entity, requested);
            state
                .sync_window_size(id, entity, target, |_| {
                    panic!("the client size request must stay deferred")
                })
                .unwrap();
        }
        state.run_frame_transition(Duration::ZERO);
        let (source, lease) = state
            .backend_windows
            .acquire_surface(id)
            .unwrap()
            .into_parts();
        let previous = WindowPresentationStamp {
            surface: lease.ready().unwrap().stamp,
            gpu_epoch: NonZeroU64::MIN,
            frame_index: 1,
            presentation_sequence: 1,
            external_texture_revision: None,
        };
        let unavailable = Arc::new(AtomicBool::new(false));
        assert!(lease.publish_presented(previous, &unavailable));
        let same_frame_redraw = WindowPresentationStamp {
            presentation_sequence: 2,
            ..previous
        };
        assert!(lease.admits_presentation(same_frame_redraw));
        assert!(lease.publish_presented(same_frame_redraw, &unavailable));
        assert_eq!(
            state.backend_windows.current_presentation(id),
            Some(same_frame_redraw)
        );
        assert_ne!(
            state.backend_windows.current_presentation(id),
            Some(previous)
        );
        assert!(!lease.admits_presentation(previous));
        assert!(!lease.publish_presented(previous, &unavailable));

        state
            .runtime
            .apply_command(move |world: &mut nara_ecs::World| {
                world
                    .get_mut::<Window>(entity)
                    .unwrap()
                    .resolution
                    .safe_area_insets = insets;
            })
            .unwrap();
        assert!(!state.frame_requested);
        state
            .sync_window_size(id, entity, target, |_| {
                panic!("updating insets must not request a physical resize")
            })
            .unwrap();
        assert!(state.frame_requested);
        let next = lease.ready().unwrap();
        assert_eq!(next.resolution, expected);
        assert_eq!(next.stamp.binding, previous.surface.binding);
        assert!(next.stamp.geometry > previous.surface.geometry);
        assert_eq!(state.backend_windows.current_presentation(id), None);

        state.service_boundary_transition(Instant::now());
        assert_eq!(
            configured_primary_window(&state.runtime)
                .unwrap()
                .resolution,
            expected
        );
        assert!(!state.frame_requested);
        assert!(lease.publish_presented(
            WindowPresentationStamp {
                surface: next.stamp,
                frame_index: 2,
                ..previous
            },
            &unavailable,
        ));
        if target == AwaitingWindowed {
            state
                .sync_window_size(id, entity, Windowed, |size| {
                    assert_eq!(size, requested);
                    None
                })
                .unwrap();
        }
        drop(source);
        lease.confirm_owner_dropped().unwrap();
        finish_unit_app(state);
    }
}

#[test]
fn client_resize_clamps_to_live_limits_and_skips_already_applied_sizes() {
    let (mut state, entity) = resize_test_app();
    let id = WindowId::PRIMARY;
    state
        .runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            let mut window = world.get_mut::<Window>(entity).unwrap();
            window.min_inner_size = Some((640, 480));
            window.max_inner_size = Some((1600, 900));
        })
        .unwrap();

    for (proposal, expected) in [((480, 1200), (640, 900)), ((1920, 360), (1600, 480))] {
        propose_extent(&mut state, entity, proposal.into());
        state
            .sync_window_size(id, entity, ClientResizeTarget::Windowed, |size| {
                assert_eq!(size, PhysicalSize::from(expected));
                Some(size)
            })
            .unwrap();
        assert_synced_extent(&state, expected);
    }

    state.run_frame_transition(Duration::ZERO);
    propose_extent(&mut state, entity, PhysicalSize::new(1920, 360));
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("the current geometry already satisfies the clamped request")
        })
        .unwrap();
    assert_synced_extent(&state, (1600, 480));
    assert!(!state.frame_requested);
    finish_unit_app(state);
}

struct TestSurface {
    source: WindowSurfaceHandleSource,
    lease: WindowSurfaceLease,
    events: Arc<Mutex<Vec<&'static str>>>,
}

#[derive(Default)]
struct PresentationObservations {
    maintained_states: Vec<RuntimeState>,
    retired_states: Vec<RuntimeState>,
    target_batches: Vec<Vec<WindowId>>,
}

// Rc intentionally proves that the concrete session does not require a Send/Sync driver.
struct TestPresentation {
    authority: BackendWindowHandles,
    observations: Rc<RefCell<PresentationObservations>>,
    released: Rc<Cell<bool>>,
    surfaces: BTreeMap<WindowId, TestSurface>,
    exit: Option<AppExit>,
    next_wake: Rc<Cell<Option<Instant>>>,
    maintain_error: Option<AppRunError>,
}

impl TestPresentation {
    fn new(authority: BackendWindowHandles) -> Self {
        Self {
            authority,
            observations: Rc::default(),
            released: Rc::new(Cell::new(true)),
            surfaces: BTreeMap::new(),
            exit: None,
            next_wake: Rc::default(),
            maintain_error: None,
        }
    }

    fn add_surface(&mut self, window_id: WindowId, events: Arc<Mutex<Vec<&'static str>>>) {
        let (source, lease) = self
            .authority
            .acquire_surface(window_id)
            .unwrap()
            .into_parts();
        self.surfaces.insert(
            window_id,
            TestSurface {
                source,
                lease,
                events,
            },
        );
    }
}

impl WinitPresentationDriver for TestPresentation {
    fn maintain(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        _now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        assert!(handles.shares_authority_with(&self.authority));
        self.observations
            .borrow_mut()
            .maintained_states
            .push(runtime.state());
        if let Some(error) = self.maintain_error.take() {
            return Err(error);
        }
        Ok(WinitPresentationProgress {
            exit: self.exit.take(),
            next_wake: self.next_wake.get(),
        })
    }

    fn retire(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        window_ids: &[WindowId],
        _now: Instant,
    ) -> Result<bool, AppRunError> {
        assert!(handles.shares_authority_with(&self.authority));
        self.observations
            .borrow_mut()
            .retired_states
            .push(runtime.state());
        self.observations
            .borrow_mut()
            .target_batches
            .push(window_ids.to_vec());
        if !self.released.get() {
            return Ok(false);
        }
        for window_id in window_ids {
            if let Some(TestSurface {
                source,
                lease,
                events,
            }) = self.surfaces.remove(window_id)
            {
                events.lock().unwrap().push("surface");
                drop(source);
                lease.confirm_owner_dropped().unwrap();
            }
        }
        Ok(true)
    }
}

fn register_test_provider(
    handles: &BackendWindowHandles,
    id: WindowId,
) -> Arc<Mutex<Vec<&'static str>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    handles
        .insert(
            id,
            WindowHandleProvider::new(Arc::new(TestWindowSource(events.clone()))),
        )
        .unwrap();
    events
}

struct PendingClose {
    released: Arc<AtomicBool>,
    polls: Arc<AtomicUsize>,
}

impl RuntimeCloseParticipant for PendingClose {
    fn begin_close(
        &mut self,
        _: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        Ok(RuntimeCloseProgress::Pending)
    }

    fn poll_close(
        &mut self,
        _: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        Ok(if self.released.load(Ordering::SeqCst) {
            RuntimeCloseProgress::Complete
        } else {
            RuntimeCloseProgress::Pending
        })
    }
}

fn pending_runtime(
    mut app: App,
    released: Arc<AtomicBool>,
    polls: Arc<AtomicUsize>,
    timeout: Duration,
) -> RuntimeInstance {
    app.register_close_participant(
        RuntimeCloseParticipantId::new("nara.test.winit-pending"),
        PendingClose { released, polls },
    )
    .unwrap();
    RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(timeout)).unwrap()
}

struct ShutdownProbe {
    fail: bool,
}
const SHUTDOWN_ID: PluginId = PluginId::new("test.winit-shutdown");
const SHUTDOWN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(SHUTDOWN_ID, PluginCategory::Backend);

impl Plugin for ShutdownProbe {
    fn declaration() -> &'static PluginDeclaration {
        &SHUTDOWN_DECLARATION
    }
    fn build(&self, _: &mut App) -> Result<(), PluginError> {
        Ok(())
    }

    fn shutdown(&self, context: &mut PluginShutdownContext<'_>) -> Result<(), PluginError> {
        context
            .world_mut()
            .insert_resource(BackendWindowHandles::default());
        if self.fail {
            Err(PluginError::SetupFailed {
                plugin: SHUTDOWN_ID,
                message: "injected shutdown failure".to_owned(),
            })
        } else {
            Ok(())
        }
    }
}

#[test]
fn construction_failure_closes_without_a_pump_and_preserves_runtime_and_driver() {
    struct ConstructionDriver(Rc<Cell<usize>>);
    impl WinitPresentationDriver for ConstructionDriver {
        fn maintain(
            &mut self,
            _: &mut RuntimeInstance,
            _: &BackendWindowHandles,
            _: Instant,
        ) -> Result<WinitPresentationProgress, AppRunError> {
            self.0.set(self.0.get() + 1);
            Ok(WinitPresentationProgress::default())
        }
        fn retire(
            &mut self,
            _: &mut RuntimeInstance,
            _: &BackendWindowHandles,
            ids: &[WindowId],
            _: Instant,
        ) -> Result<bool, AppRunError> {
            assert!(ids.is_empty());
            Ok(true)
        }
    }
    let runtime = start_runtime(App::new());
    let generation = runtime.generation();
    let calls = Rc::new(Cell::new(0));
    let session = WinitRunner::default().run_with_presentation_on(
        runtime,
        Box::new(ConstructionDriver(calls.clone())),
        Duration::from_secs(1),
        None,
    );
    assert!(session.event_loop.is_none());
    assert!(session.is_retired());
    assert_eq!(session.runtime().generation(), generation);
    assert!(calls.get() >= 1);
    let retired = session.into_retired().ok().unwrap();
    assert!(retired.event_loop.is_none());
    assert_eq!(retired.runtime.state(), RuntimeState::Stopped);
    assert_eq!(
        retired.result,
        Err(AppRunError::runner("backend window authority is missing"))
    );
}

#[test]
fn platform_only_run_rejects_an_explicit_presentation_expectation() {
    let mut app = window_app();
    app.insert_resource(WindowPresentationRequirement::new("test.expected"))
        .unwrap();
    let session = WinitRunner::default().run(start_runtime(app));
    assert!(session.event_loop.is_none());
    let retired = session.into_retired().ok().unwrap();
    assert!(
        retired
            .result
            .unwrap_err()
            .to_string()
            .contains("expected presentation backend")
    );
}

#[test]
fn post_host_exit_begins_shutdown_without_another_simulation_frame() {
    let app = window_app();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let mut driver = TestPresentation::new(handles);
    driver.exit = Some(AppExit::Requested);
    let observations = driver.observations.clone();
    let runtime = start_runtime(app);
    let before = runtime.world().resource::<RealTime>().frame;
    let mut state = WinitApp::new(
        runtime,
        Box::new(driver),
        WinitControlFlow::Wait,
        Duration::from_secs(1),
    );
    state.set_native_resumed(true);
    state.run_frame_transition(Duration::ZERO);
    assert_eq!(state.exit, AppExit::Requested);
    assert!(state.shutdown.is_started());
    assert_eq!(
        state.runtime.world().resource::<RealTime>().frame,
        before + 1
    );
    assert_eq!(
        observations.borrow().maintained_states.first(),
        Some(&RuntimeState::Running)
    );
    finish_unit_app(state);
}

#[test]
fn maintenance_without_capture_arranges_wait_until_without_simulation() {
    let app = window_app();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let now = Instant::now();
    let wake = now + Duration::from_millis(30);
    let driver = TestPresentation::new(handles);
    driver.next_wake.set(Some(wake));
    let requested_wake = driver.next_wake.clone();
    let mut state = WinitApp::new(
        start_runtime(app),
        Box::new(driver),
        WinitControlFlow::Wait,
        Duration::from_secs(1),
    );
    state.set_native_resumed(true);
    state.frame_requested = false;
    let frame = state.runtime.world().resource::<RealTime>().frame;
    assert!(!state.maintain_presentation(now));
    assert_eq!(
        state.running_directive(),
        EventLoopDirective::WaitUntil(wake)
    );
    assert_eq!(state.pump_timeout(now), Some(Duration::from_millis(30)));
    assert_eq!(state.runtime.world().resource::<RealTime>().frame, frame);
    requested_wake.set(None);
    assert!(!state.maintain_presentation(now));
    assert_eq!(state.running_directive(), EventLoopDirective::Wait);
    assert_eq!(state.pump_timeout(now), None);
    finish_unit_app(state);
}

#[test]
fn runtime_fault_still_services_presentation_before_shutdown() {
    let app = window_app();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let driver = TestPresentation::new(handles);
    let observations = driver.observations.clone();
    let runtime = start_runtime(app);
    runtime.fault_reporter().report(RuntimeFault::engine(
        RuntimeFaultKind::RequiredService,
        "test.winit-drive-fault",
    ));
    let mut state = WinitApp::new(
        runtime,
        Box::new(driver),
        WinitControlFlow::Poll,
        Duration::from_secs(1),
    );
    state.run_frame_transition(Duration::ZERO);
    assert_eq!(
        observations.borrow().maintained_states.first(),
        Some(&RuntimeState::Faulted)
    );
    assert!(matches!(
        state.primary_failure,
        Some(AppRunError::ManagedRuntime {
            fault_source: "test.winit-drive-fault",
            ..
        })
    ));
    finish_unit_app(state);
}

#[test]
fn physical_retirement_uses_original_authority_after_world_replacement_and_stop() {
    let mut app = window_app();
    app.add_plugin(ShutdownProbe { fail: false }).unwrap();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let events = register_test_provider(&handles, WindowId::PRIMARY);
    let mut driver = TestPresentation::new(handles.clone());
    driver.add_surface(WindowId::PRIMARY, events.clone());
    driver.released.set(false);
    let released = driver.released.clone();
    let observations = driver.observations.clone();
    let mut state = WinitApp::new(
        start_runtime(app),
        Box::new(driver),
        WinitControlFlow::Wait,
        Duration::from_secs(1),
    );
    state.owned_window_ids.insert(WindowId::PRIMARY);
    state.begin_shutdown_transition(Instant::now());
    state.poll_native_shutdown_once(Instant::now());
    assert_eq!(state.runtime.state(), RuntimeState::Stopped);
    assert!(
        !handles.shares_authority_with(state.runtime.world().resource::<BackendWindowHandles>())
    );
    assert!(events.lock().unwrap().is_empty());
    assert!(handles.snapshot(WindowId::PRIMARY).unwrap().surface_active);
    assert_eq!(state.shutdown, WinitShutdownState::Retiring);
    released.set(true);
    state.poll_native_shutdown_once(Instant::now());
    assert_eq!(*events.lock().unwrap(), vec!["surface", "provider"]);
    assert!(
        observations
            .borrow()
            .retired_states
            .contains(&RuntimeState::Stopped)
    );
    assert!(
        observations
            .borrow()
            .maintained_states
            .contains(&RuntimeState::Stopped)
    );
    handles.mark_native_destroyed(WindowId::PRIMARY).unwrap();
    finish_unit_app(state);
}

#[test]
fn destroyed_while_retiring_before_surface_release_remains_a_failure() {
    let app = window_app();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let events = register_test_provider(&handles, WindowId::PRIMARY);
    let mut driver = TestPresentation::new(handles.clone());
    driver.add_surface(WindowId::PRIMARY, events.clone());
    driver.released.set(false);
    let released = driver.released.clone();
    let mut state = WinitApp::new(
        start_runtime(app),
        Box::new(driver),
        WinitControlFlow::Wait,
        Duration::from_secs(1),
    );
    let native_id = WinitWindowId::dummy();
    state.owned_window_ids.insert(WindowId::PRIMARY);
    state
        .nara_windows_by_winit
        .insert(native_id, WindowId::PRIMARY);
    state.begin_shutdown_transition(Instant::now());
    assert_eq!(state.shutdown, WinitShutdownState::Retiring);
    assert_eq!(
        handles.snapshot(WindowId::PRIMARY).unwrap().phase,
        WindowTargetPhase::RetireRequested
    );

    state
        .handle_destroyed_window(native_id, Instant::now())
        .unwrap();
    state.poll_native_shutdown_once(Instant::now());
    assert_eq!(state.runtime.state(), RuntimeState::Stopped);
    assert_eq!(state.shutdown, WinitShutdownState::Retiring);
    assert!(handles.snapshot(WindowId::PRIMARY).unwrap().surface_active);
    assert!(events.lock().unwrap().is_empty());
    let expected = AppRunError::runner("native window was destroyed before controlled retirement");
    assert_eq!(state.failure(), Some(expected.clone()));
    assert_eq!(state.native_retirement_failure, Some(expected.clone()));

    released.set(true);
    assert_eq!(
        state.poll_native_shutdown_once(Instant::now()),
        EventLoopDirective::Exit
    );
    assert_eq!(state.shutdown, WinitShutdownState::Complete);
    let snapshot = handles.snapshot(WindowId::PRIMARY).unwrap();
    assert_eq!(snapshot.phase, WindowTargetPhase::NativeDestroyed);
    assert_eq!(snapshot.fault, Some(WindowTargetFault::ExternallyDestroyed));
    assert_eq!(*events.lock().unwrap(), vec!["surface", "provider"]);
    let session = WinitSession {
        app: Some(state),
        event_loop: None,
        executed: true,
    };
    assert_eq!(session.into_retired().unwrap().result, Err(expected));
}

#[test]
fn session_does_not_release_foreign_registered_targets() {
    let app = window_app();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let own_events = register_test_provider(&handles, WindowId::PRIMARY);
    let foreign = WindowId::new(2);
    let foreign_events = register_test_provider(&handles, foreign);
    let mut state = platform_app(start_runtime(app));
    state.owned_window_ids.insert(WindowId::PRIMARY);
    state.begin_shutdown_transition(Instant::now());
    assert_eq!(*own_events.lock().unwrap(), vec!["provider"]);
    assert!(foreign_events.lock().unwrap().is_empty());
    assert_eq!(
        handles.snapshot(foreign).unwrap().phase,
        WindowTargetPhase::Active
    );
    handles.mark_native_destroyed(WindowId::PRIMARY).unwrap();
    finish_unit_app(state);
    handles.request_retirement(foreign).unwrap();
    handles.release_provider(foreign).unwrap();
}

#[test]
fn externally_destroyed_is_sticky_and_duplicate_destroyed_is_ignored() {
    let app = window_app();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let events = register_test_provider(&handles, WindowId::PRIMARY);
    let mut state = platform_app(start_runtime(app));
    let native_id = WinitWindowId::dummy();
    state.owned_window_ids.insert(WindowId::PRIMARY);
    state
        .nara_windows_by_winit
        .insert(native_id, WindowId::PRIMARY);
    state
        .handle_destroyed_window(native_id, Instant::now())
        .unwrap();
    assert!(
        state
            .failure()
            .unwrap()
            .to_string()
            .contains("destroyed before controlled retirement")
    );
    assert_eq!(
        handles.snapshot(WindowId::PRIMARY).unwrap().fault,
        Some(WindowTargetFault::ExternallyDestroyed)
    );
    assert_eq!(*events.lock().unwrap(), vec!["provider"]);
    assert_eq!(
        state
            .handle_destroyed_window(native_id, Instant::now())
            .unwrap(),
        EventLoopDirective::None
    );
    assert_eq!(
        state.runtime.world().resource::<WindowEvents>().as_slice(),
        &[WindowEvent::Closed {
            window_id: WindowId::PRIMARY
        }]
    );
    finish_unit_app(state);
}

#[test]
fn native_budget_is_independent_of_the_original_runtime_close_policy() {
    let released = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(AtomicUsize::new(0));
    let runtime = pending_runtime(
        window_app(),
        released.clone(),
        polls,
        Duration::from_secs(60),
    );
    let mut state = platform_app(runtime);
    state.native_retirement_budget = Duration::ZERO;
    let mut session = WinitSession {
        app: Some(state),
        event_loop: None,
        executed: false,
    };
    assert_eq!(session.execute(), WinitRunProgress::Incomplete);
    assert_eq!(session.runtime().state(), RuntimeState::Stopping);
    let generation = session.runtime().generation();
    let original = session.app.as_ref().unwrap().failure();
    session = *session.into_retired().err().unwrap();
    assert_eq!(session.runtime().generation(), generation);
    released.store(true, Ordering::SeqCst);
    assert_eq!(session.execute(), WinitRunProgress::Retired);
    let retired = session.into_retired().ok().unwrap();
    assert_eq!(retired.runtime.state(), RuntimeState::Stopped);
    assert_eq!(retired.result, Err(original.unwrap()));
}

#[test]
fn close_incomplete_requires_retry_close_and_retains_diagnostics() {
    let released = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(AtomicUsize::new(0));
    let runtime = pending_runtime(
        window_app(),
        released.clone(),
        polls.clone(),
        Duration::ZERO,
    );
    let mut state = platform_app(runtime);
    state.begin_shutdown_transition(Instant::now());
    state.poll_native_shutdown_once(Instant::now());
    assert_eq!(state.runtime.state(), RuntimeState::CloseIncomplete);
    let before = polls.load(Ordering::SeqCst);
    state.poll_native_shutdown_once(Instant::now());
    assert_eq!(polls.load(Ordering::SeqCst), before);
    let original = state.failure();
    released.store(true, Ordering::SeqCst);
    let mut session = WinitSession {
        app: Some(state),
        event_loop: None,
        executed: true,
    };
    assert_eq!(session.execute(), WinitRunProgress::Retired);
    assert!(polls.load(Ordering::SeqCst) > before);
    let retired = session.into_retired().ok().unwrap();
    assert_eq!(retired.runtime.state(), RuntimeState::Stopped);
    assert_eq!(retired.result, Err(original.unwrap()));
}

#[test]
fn failure_observation_does_not_consume_primary_runtime_or_native_errors() {
    let mut app = window_app();
    app.add_plugin(ShutdownProbe { fail: true }).unwrap();
    let handles = app.world().resource::<BackendWindowHandles>().clone();
    let mut driver = TestPresentation::new(handles);
    let presentation = AppRunError::runner("presentation maintenance failed");
    driver.maintain_error = Some(presentation.clone());
    let mut state = WinitApp::new(
        start_runtime(app),
        Box::new(driver),
        WinitControlFlow::Poll,
        Duration::from_secs(1),
    );
    let primary = AppRunError::runner("original pump failure");
    let native = AppRunError::runner("native deadline expired");
    state.record_primary_failure(primary.clone());
    state.record_native_retirement_failure(native.clone());
    state.begin_shutdown_transition(Instant::now());
    state.poll_native_shutdown_once(Instant::now());
    let expected = AppRunError::runner_teardown(
        AppRunError::runner_teardown(
            AppRunError::runner_teardown(primary, presentation),
            AppRunError::runner("managed runtime close failed"),
        ),
        native,
    );
    assert_eq!(state.failure(), Some(expected.clone()));
    assert_eq!(state.failure(), Some(expected));
    finish_unit_app(state);
}

#[test]
fn completed_close_error_is_terminal_without_leaving_a_live_runtime() {
    struct CompletedCloseError;
    impl RuntimeCloseParticipant for CompletedCloseError {
        fn begin_close(
            &mut self,
            _: &mut RuntimeCloseContext<'_>,
        ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
            Ok(RuntimeCloseProgress::CompleteWithError {
                code: "test.winit-completed-close-error",
            })
        }
        fn poll_close(
            &mut self,
            _: &mut RuntimeCloseContext<'_>,
        ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
            panic!("a completed participant must not be polled again")
        }
    }
    let mut app = window_app();
    app.register_close_participant(
        RuntimeCloseParticipantId::new("test.winit-completed"),
        CompletedCloseError,
    )
    .unwrap();
    let runtime = RuntimeInstance::start(app).unwrap();
    let mut state = platform_app(runtime);
    state.begin_shutdown_transition(Instant::now());
    state.poll_native_shutdown_once(Instant::now());
    assert_eq!(state.runtime.state(), RuntimeState::Stopped);
    assert!(state.runtime.close_evidence().has_terminal_failure());
    assert_eq!(
        state.failure(),
        Some(AppRunError::runner("managed runtime close failed"))
    );
    finish_unit_app(state);
}

#[test]
fn retiring_session_ignores_close_input_and_accepts_destroyed() {
    for state in [WinitShutdownState::Retiring, WinitShutdownState::Complete] {
        assert!(!should_process_window_event_during_shutdown(
            state,
            &WinitWindowEvent::CloseRequested
        ));
        assert!(should_process_window_event_during_shutdown(
            state,
            &WinitWindowEvent::Destroyed
        ));
    }
    assert!(should_process_window_event_during_shutdown(
        WinitShutdownState::Running,
        &WinitWindowEvent::CloseRequested
    ));
}

#[test]
fn reported_insets_survive_stale_ecs_values_and_invalid_proposals() {
    let (mut state, entity) = resize_test_app();
    let id = WindowId::PRIMARY;
    let insets = WindowSafeAreaInsets::new(3.0, 4.0, 5.0, 6.0).unwrap();
    let expected = WindowResolution::new(800, 600).with_safe_area_insets(insets);
    state.publish_window_resize(id, expected).unwrap();
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("inset-only report")
        })
        .unwrap();
    state.run_frame_transition(Duration::ZERO);
    assert_eq!(
        configured_primary_window(&state.runtime)
            .unwrap()
            .resolution,
        expected
    );
    state
        .runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            world
                .get_mut::<Window>(entity)
                .unwrap()
                .resolution
                .safe_area_insets
                .top = f32::NAN;
        })
        .unwrap();
    let stamp = state.backend_windows.surface_lifecycle(id).unwrap();
    state
        .sync_window_size(id, entity, ClientResizeTarget::Windowed, |_| {
            panic!("invalid insets")
        })
        .unwrap();
    assert_eq!(state.backend_windows.surface_lifecycle(id).unwrap(), stamp);
    finish_unit_app(state);
}

use nara_app::{
    App, AppExitRequests, CoreStage, Plugin, PluginError, RuntimeDriverScope, RuntimeState,
    RuntimeWorldAccessError,
};
use nara_ecs::{
    Query, ResMut, Resource, World,
    schedule::{IntoScheduleConfigs, SystemSet},
};

use crate::{
    CursorGrabMode, FileDropEvent, Monitors, PresentMode, PrimaryWindow, PrimaryWindowId, Window,
    WindowCloseRequests, WindowEvent, WindowEvents, WindowId, WindowLevel, WindowMode,
    WindowResolution, WindowSafeAreaInsets, backend,
};

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, SystemSet)]
pub enum WindowSet {
    ApplyEvents,
}

const MAX_PENDING_WINDOW_EVENTS: usize = 4_096;

// Keep driver work queued until First, including across exact ticks that skip frame ingress.
#[derive(Debug, Default, Resource)]
struct PendingWindowEvents(Vec<WindowEvent>);

/// Tracks the extent last published to ECS for the Winit-owned window. The backend registry
/// separately tracks the latest reported geometry, even before the frame applies its events.
#[derive(Debug, Resource)]
pub(crate) struct WindowResizeSync {
    id: WindowId,
    published_extent: (u32, u32),
    published_insets: WindowSafeAreaInsets,
    #[cfg(feature = "winit")]
    deferred_extent: Option<(u32, u32)>,
}

impl WindowResizeSync {
    #[cfg(feature = "winit")]
    pub(crate) fn new(window: &Window) -> Self {
        Self {
            id: window.id,
            published_extent: window.resolution.physical_extent(),
            published_insets: window.resolution.safe_area_insets,
            deferred_extent: None,
        }
    }

    pub(crate) fn requested_extent(&self, window: &Window) -> Option<(u32, u32)> {
        let extent = window.resolution.physical_extent();
        (window.id == self.id && extent != self.published_extent).then_some(extent)
    }

    pub(crate) fn requested_insets(&self, window: &Window) -> Option<WindowSafeAreaInsets> {
        let insets = window.resolution.safe_area_insets;
        (window.id == self.id && insets.is_valid() && insets != self.published_insets)
            .then_some(insets)
    }

    #[cfg(feature = "winit")]
    pub(crate) fn deferred_extent(&self) -> Option<(u32, u32)> {
        self.deferred_extent
    }

    #[cfg(feature = "winit")]
    pub(crate) fn finish_request(
        &mut self,
        resolution: WindowResolution,
        deferred_extent: Option<(u32, u32)>,
    ) {
        self.published_extent = resolution.physical_extent();
        self.published_insets = resolution.safe_area_insets;
        self.deferred_extent = deferred_extent;
    }

    fn resolve_report(
        &mut self,
        window: &Window,
        resolution: WindowResolution,
    ) -> WindowResolution {
        let insets = self
            .requested_insets(window)
            .unwrap_or(resolution.safe_area_insets);
        self.published_insets = resolution.safe_area_insets;
        if self.requested_extent(window).is_some() {
            // A resize can arrive after the game writes a new extent but before the runner
            // consumes it. Keep the proposal while updating the OS-owned scale factor.
            window
                .resolution
                .with_scale_factor(resolution.scale_factor)
                .with_safe_area_insets(insets)
        } else {
            self.published_extent = resolution.physical_extent();
            resolution.with_safe_area_insets(insets)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WindowDriverEventError {
    #[error("managed window driver access failed")]
    Access(#[from] RuntimeWorldAccessError),
    #[error("window events are unavailable while the runtime is {0:?}")]
    Unavailable(RuntimeState),
    #[error("the bounded window driver event queue is full")]
    CapacityExceeded,
    #[error("window safe area insets must be finite and non-negative")]
    InvalidSafeAreaInsets,
    #[error(transparent)]
    Target(#[from] backend::WindowTargetError),
}

pub fn apply_window_event(world: &mut World, event: &WindowEvent) {
    if !valid_event_geometry(event) {
        return;
    }
    let _ = update_surface_lifecycle(world, event);
    let window_id = event.window_id();
    if matches!(event, WindowEvent::CloseRequested { .. }) {
        if !world.contains_resource::<WindowCloseRequests>() {
            world.insert_resource(WindowCloseRequests::default());
        }
        world
            .resource_mut::<WindowCloseRequests>()
            .request(window_id);
    }

    let mut query = world.query::<&mut Window>();

    for mut window in query.iter_mut(world) {
        if window_event_changes_window(&window, event) {
            apply_window_event_to_window(&mut window, event);
        }
    }
}

fn window_event_changes_window(window: &Window, event: &WindowEvent) -> bool {
    if window.id != event.window_id() {
        return false;
    }

    match event {
        WindowEvent::Resized { resolution, .. } => window.resolution != *resolution,
        WindowEvent::Focused { focused, .. } => window.focused != *focused,
        WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
            window.resolution.scale_factor != *scale_factor
        }
        WindowEvent::Created { .. }
        | WindowEvent::Occluded { .. }
        | WindowEvent::CloseRequested { .. }
        | WindowEvent::Closed { .. }
        | WindowEvent::RedrawRequested { .. } => false,
    }
}

fn apply_window_event_to_window(window: &mut Window, event: &WindowEvent) {
    match event {
        WindowEvent::Resized { resolution, .. } => {
            window.resolution = *resolution;
        }
        WindowEvent::Focused { focused, .. } => {
            window.focused = *focused;
        }
        WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
            window.resolution.scale_factor = *scale_factor;
        }
        WindowEvent::Created { .. }
        | WindowEvent::Occluded { .. }
        | WindowEvent::CloseRequested { .. }
        | WindowEvent::Closed { .. }
        | WindowEvent::RedrawRequested { .. } => {}
    }
}

fn update_surface_lifecycle(
    world: &World,
    event: &WindowEvent,
) -> Result<(), backend::WindowTargetError> {
    let Some(handles) = world.get_resource::<backend::BackendWindowHandles>() else {
        return Ok(());
    };
    let id = event.window_id();
    let Some(current) = handles.surface_lifecycle(id) else {
        return Ok(());
    };
    match *event {
        WindowEvent::Resized { resolution, .. } => {
            handles.update_geometry(id, resolution)?;
        }
        WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
            handles.update_geometry(id, current.resolution.with_scale_factor(scale_factor))?;
        }
        WindowEvent::Occluded { occluded, .. } => handles.set_occluded(id, occluded),
        _ => {}
    }
    Ok(())
}

fn valid_event_geometry(event: &WindowEvent) -> bool {
    !matches!(event, WindowEvent::Resized { resolution, .. } if !resolution.safe_area_insets.is_valid())
}

pub fn push_window_event(world: &mut World, event: WindowEvent) {
    if !valid_event_geometry(&event) {
        return;
    }
    if !world.contains_resource::<WindowEvents>() {
        world.insert_resource(WindowEvents::default());
    }
    apply_window_event(world, &event);
    world.resource_mut::<WindowEvents>().push(event);
}

/// Queues a platform event for state synchronization and publishes its frame observation.
pub fn push_window_driver_event(
    scope: &mut RuntimeDriverScope<'_>,
    event: WindowEvent,
) -> Result<(), WindowDriverEventError> {
    if !valid_event_geometry(&event) {
        return Err(WindowDriverEventError::InvalidSafeAreaInsets);
    }
    let state = scope.state();
    if !matches!(state, RuntimeState::Running | RuntimeState::Paused) {
        return Err(WindowDriverEventError::Unavailable(state));
    }
    scope.apply_command(move |world: &mut World| {
        let pending = world.get_resource::<PendingWindowEvents>().ok_or(
            RuntimeWorldAccessError::MissingResource {
                type_name: std::any::type_name::<PendingWindowEvents>(),
            },
        )?;
        if !world.contains_resource::<WindowEvents>() {
            return Err(RuntimeWorldAccessError::MissingResource {
                type_name: std::any::type_name::<WindowEvents>(),
            }
            .into());
        }
        if pending.0.len() >= MAX_PENDING_WINDOW_EVENTS {
            return Err(WindowDriverEventError::CapacityExceeded);
        }
        update_surface_lifecycle(world, &event)?;
        world
            .resource_mut::<PendingWindowEvents>()
            .0
            .push(event.clone());
        world.resource_mut::<WindowEvents>().push(event);
        Ok(())
    })
}

#[derive(Debug, Clone)]
pub struct WindowPlugin {
    pub primary_window: Option<Window>,
}

pub const WINDOW_PLUGIN_ID: nara_app::PluginId = nara_app::PluginId::new("nara.window");
const WINDOW_PLUGIN_DEFINITION_ID: nara_app::PluginDefinitionId =
    nara_app::PluginDefinitionId::new("nara.window.configured", 2);
pub const WINDOW_PLUGIN_DECLARATION: nara_app::PluginDeclaration =
    nara_app::PluginDeclaration::new(WINDOW_PLUGIN_ID, nara_app::PluginCategory::Platform);

/// Creates a repeatable window plugin definition from primary-window data.
#[must_use]
pub fn plugin(primary_window: Option<Window>) -> nara_app::PluginDefinition {
    let canonical_configuration = window_plugin_configuration(primary_window.as_ref());
    nara_app::PluginDefinition::infallible::<WindowPlugin, _>(
        WINDOW_PLUGIN_DEFINITION_ID,
        canonical_configuration,
        move || WindowPlugin {
            primary_window: primary_window.clone(),
        },
    )
}

fn window_plugin_configuration(primary_window: Option<&Window>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(
        primary_window.map_or(32, |window| 112_usize.saturating_add(window.title.len())),
    );
    bytes.extend_from_slice(b"nara.window.plugin-config.v1\0");
    let Some(window) = primary_window else {
        bytes.push(0);
        return bytes;
    };
    bytes.push(1);
    bytes.extend_from_slice(&window.id.get().to_le_bytes());
    bytes.extend_from_slice(&(window.title.len() as u64).to_le_bytes());
    bytes.extend_from_slice(window.title.as_bytes());
    bytes.extend_from_slice(&window.resolution.physical_width.to_le_bytes());
    bytes.extend_from_slice(&window.resolution.physical_height.to_le_bytes());
    bytes.extend_from_slice(&window.resolution.scale_factor.to_bits().to_le_bytes());
    let WindowSafeAreaInsets {
        left,
        top,
        right,
        bottom,
    } = window.resolution.safe_area_insets;
    for inset in [left, top, right, bottom] {
        bytes.extend_from_slice(&inset.to_bits().to_le_bytes());
    }
    bytes.push(match window.mode {
        WindowMode::Windowed => 0,
        WindowMode::BorderlessFullscreen => 1,
        WindowMode::Fullscreen => 2,
    });
    bytes.push(match window.present_mode {
        PresentMode::AutoVsync => 0,
        PresentMode::AutoNoVsync => 1,
        PresentMode::Fifo => 2,
        PresentMode::Immediate => 3,
        PresentMode::Mailbox => 4,
    });
    bytes.push(u8::from(window.resizable));
    bytes.push(u8::from(window.focused));
    bytes.push(u8::from(window.decorations));
    bytes.push(u8::from(window.transparent));
    bytes.push(match window.window_level {
        WindowLevel::Normal => 0,
        WindowLevel::AlwaysOnTop => 1,
        WindowLevel::AlwaysOnBottom => 2,
    });
    for limit in [window.min_inner_size, window.max_inner_size] {
        if let Some((width, height)) = limit {
            bytes.push(1);
            bytes.extend_from_slice(&width.to_le_bytes());
            bytes.extend_from_slice(&height.to_le_bytes());
        } else {
            bytes.push(0);
        }
    }
    bytes.push(window.initial_cursor.icon as u8);
    bytes.push(u8::from(window.initial_cursor.visible));
    bytes.push(match window.initial_cursor.grab_mode {
        CursorGrabMode::None => 0,
        CursorGrabMode::Confined => 1,
        CursorGrabMode::Locked => 2,
    });
    bytes
}

impl Default for WindowPlugin {
    fn default() -> Self {
        Self {
            primary_window: Some(Window::default()),
        }
    }
}

impl Plugin for WindowPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        &WINDOW_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<WindowEvents>()?;
        app.init_resource::<PendingWindowEvents>()?;
        app.init_resource::<WindowCloseRequests>()?;
        app.init_resource::<Monitors>()?;
        app.add_message::<FileDropEvent>()?;
        app.init_resource::<backend::BackendWindowHandles>()?;
        app.insert_resource(PrimaryWindowId::default())?;

        if let Some(window) = &self.primary_window {
            let primary_id = window.id;
            app.insert_resource(PrimaryWindowId(primary_id))?;
            app.world_mut()?.spawn((window.clone(), PrimaryWindow));
        }
        app.configure_sets(
            CoreStage::First,
            WindowSet::ApplyEvents.in_set(nara_app::FrameIngress),
        )?;
        app.add_systems(
            CoreStage::First,
            apply_pending_window_events.in_set(WindowSet::ApplyEvents),
        )?;
        app.add_systems(
            CoreStage::Last,
            (
                request_exit_for_uncancelled_close,
                clear_window_frame_events,
            )
                .chain(),
        )?;
        Ok(())
    }
}

fn apply_pending_window_events(
    mut pending: ResMut<PendingWindowEvents>,
    mut close_requests: ResMut<WindowCloseRequests>,
    mut resize_sync: Option<ResMut<WindowResizeSync>>,
    mut windows: Query<&mut Window>,
) {
    for event in pending.0.drain(..) {
        if matches!(event, WindowEvent::CloseRequested { .. }) {
            close_requests.request(event.window_id());
        }
        if matches!(
            &event,
            WindowEvent::Resized { .. }
                | WindowEvent::Focused { .. }
                | WindowEvent::ScaleFactorChanged { .. }
        ) {
            for mut window in &mut windows {
                if let WindowEvent::Resized {
                    window_id,
                    resolution,
                } = &event
                    && *window_id == window.id
                    && let Some(sync) = resize_sync
                        .as_deref_mut()
                        .filter(|sync| sync.id == window.id)
                {
                    let resolution = sync.resolve_report(&window, *resolution);
                    if window.resolution != resolution {
                        window.resolution = resolution;
                    }
                } else if window_event_changes_window(&window, &event) {
                    apply_window_event_to_window(&mut window, &event);
                }
            }
        }
    }
}

fn request_exit_for_uncancelled_close(
    close_requests: ResMut<WindowCloseRequests>,
    mut exit_requests: ResMut<AppExitRequests>,
) {
    if close_requests.has_uncancelled() {
        exit_requests.request_exit();
    }
}

fn clear_window_frame_events(
    mut events: ResMut<WindowEvents>,
    mut close_requests: ResMut<WindowCloseRequests>,
) {
    events.clear();
    close_requests.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WindowResolution;
    use nara_ecs::Changed;
    use std::time::Duration;

    #[derive(Debug, Default, Resource)]
    struct ChangedWindowIds(Vec<WindowId>);

    fn clear_changed_window_ids(world: &mut World) {
        world.resource_mut::<ChangedWindowIds>().0.clear();
    }

    fn record_changed_windows(
        changed: Query<&Window, Changed<Window>>,
        mut ids: ResMut<ChangedWindowIds>,
    ) {
        ids.0.extend(changed.iter().map(|window| window.id));
    }

    #[test]
    fn window_plugin_spawns_primary_window_data() {
        let mut app = App::new();
        app.add_plugin(WindowPlugin::default()).unwrap();

        assert_eq!(
            app.world().resource::<PrimaryWindowId>().0,
            WindowId::PRIMARY
        );
        assert!(
            !app.world()
                .resource::<backend::BackendWindowHandles>()
                .is_registered(WindowId::PRIMARY)
        );

        let world = app.world_mut().expect("app should allow world mutation");
        let mut query = world.query::<(&Window, &PrimaryWindow)>();
        let windows = query.iter(world).collect::<Vec<_>>();

        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].0.id, WindowId::PRIMARY);
    }

    #[test]
    fn window_plugin_definition_binds_canonical_window_configuration() {
        let window = Window::new("configured", WindowResolution::new(960, 540));
        let mut app = App::new();
        app.add_plugins(plugin(Some(window.clone()))).unwrap();
        app.add_plugins(plugin(Some(window.clone()))).unwrap();

        let changed = plugin(Some(Window::new(
            "changed",
            WindowResolution::new(960, 540),
        )));
        assert!(matches!(
            app.add_plugins(changed),
            Err(nara_app::AddPluginsError::Plan(
                nara_app::PluginPlanError::Duplicate {
                    plugin: WINDOW_PLUGIN_ID,
                }
            ))
        ));
        let mut query = app
            .world()
            .iter_entities()
            .filter_map(|entity| entity.get::<Window>());

        assert_eq!(query.next(), Some(&window));
        assert_eq!(query.next(), None);
    }

    #[test]
    fn window_plugin_definition_distinguishes_desktop_properties_and_cursor() {
        use crate::{CursorGrabMode, CursorIcon, CursorOptions, WindowLevel, WindowSafeAreaInsets};

        let window = Window::default();
        let mut app = App::new();
        app.add_plugins(plugin(Some(window.clone()))).unwrap();

        for changed in [
            window.clone().with_resizable(false),
            window.clone().with_decorations(false),
            window.clone().with_transparent(true),
            window
                .clone()
                .with_window_level(WindowLevel::AlwaysOnBottom),
            window.clone().with_min_inner_size((640, 480)),
            window.clone().with_max_inner_size((1600, 900)),
            window.clone().with_cursor(CursorOptions {
                icon: CursorIcon::Text,
                ..CursorOptions::default()
            }),
            window
                .clone()
                .with_cursor(CursorOptions::default().with_visible(false)),
            window
                .clone()
                .with_cursor(CursorOptions::default().with_grab_mode(CursorGrabMode::Locked)),
            Window {
                resolution: window
                    .resolution
                    .with_safe_area_insets(WindowSafeAreaInsets::new(1.0, 2.0, 3.0, 4.0).unwrap()),
                ..window.clone()
            },
        ] {
            assert!(matches!(
                app.add_plugins(plugin(Some(changed))),
                Err(nara_app::AddPluginsError::Plan(
                    nara_app::PluginPlanError::Duplicate {
                        plugin: WINDOW_PLUGIN_ID
                    }
                ))
            ));
        }
    }

    #[test]
    fn resize_event_updates_matching_window_and_records_event() {
        let mut world = World::new();
        world.insert_resource(WindowEvents::default());
        world.spawn((Window::default(), PrimaryWindow));

        let resolution = WindowResolution::new(640, 480);
        push_window_event(
            &mut world,
            WindowEvent::Resized {
                window_id: WindowId::PRIMARY,
                resolution,
            },
        );

        let mut query = world.query::<&Window>();
        let window = query.single(&world).unwrap();

        assert_eq!(window.resolution, resolution);
        assert_eq!(world.resource::<WindowEvents>().as_slice().len(), 1);
    }

    #[test]
    fn focus_event_updates_window_and_close_event_records_frame_request() {
        let mut world = World::new();
        world.spawn((Window::default(), PrimaryWindow));

        push_window_event(
            &mut world,
            WindowEvent::Focused {
                window_id: WindowId::PRIMARY,
                focused: false,
            },
        );
        push_window_event(
            &mut world,
            WindowEvent::CloseRequested {
                window_id: WindowId::PRIMARY,
            },
        );

        let mut query = world.query::<&Window>();
        let window = query.single(&world).unwrap();

        assert!(!window.focused);
        assert!(
            world
                .resource::<WindowCloseRequests>()
                .is_requested(WindowId::PRIMARY)
        );
    }

    #[test]
    fn direct_events_mark_only_semantically_changed_windows() {
        let mut world = World::new();
        world.spawn(Window::default());
        let secondary_id = WindowId::new(2);
        world.spawn(Window::default().with_id(secondary_id));
        world.clear_trackers();

        apply_window_event(
            &mut world,
            &WindowEvent::RedrawRequested {
                window_id: WindowId::PRIMARY,
            },
        );
        let mut changed = world.query_filtered::<&Window, Changed<Window>>();
        assert!(changed.iter(&world).next().is_none());

        let resolution = WindowResolution::new(640, 480);
        apply_window_event(
            &mut world,
            &WindowEvent::Resized {
                window_id: WindowId::PRIMARY,
                resolution,
            },
        );
        let changed_ids = changed
            .iter(&world)
            .map(|window| window.id)
            .collect::<Vec<_>>();
        assert_eq!(changed_ids, [WindowId::PRIMARY]);

        world.clear_trackers();
        apply_window_event(
            &mut world,
            &WindowEvent::Resized {
                window_id: WindowId::PRIMARY,
                resolution,
            },
        );
        assert!(changed.iter(&world).next().is_none());
        assert!(world.iter_entities().any(|entity| {
            entity
                .get::<Window>()
                .is_some_and(|window| window.id == secondary_id)
        }));
    }

    #[test]
    fn driver_events_change_only_the_matching_window_when_state_changes() {
        let mut app = App::new();
        app.add_plugin(WindowPlugin::default()).unwrap();
        let secondary_id = WindowId::new(2);
        app.world_mut()
            .unwrap()
            .spawn(Window::default().with_id(secondary_id));
        app.insert_resource(ChangedWindowIds::default()).unwrap();
        app.add_systems(CoreStage::Update, record_changed_windows)
            .unwrap();
        let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
        runtime.drive(Duration::ZERO).unwrap();
        runtime
            .with_driver_scope(|scope| {
                scope.apply_command(clear_changed_window_ids);
            })
            .map(|outcome| {
                assert!(outcome.post_operation_fault.is_none());
                outcome.output
            })
            .unwrap();

        runtime
            .with_driver_scope(|scope| {
                push_window_driver_event(
                    scope,
                    WindowEvent::RedrawRequested {
                        window_id: WindowId::PRIMARY,
                    },
                )
            })
            .map(|outcome| {
                assert!(outcome.post_operation_fault.is_none());
                outcome.output
            })
            .unwrap()
            .unwrap();
        runtime.drive(Duration::ZERO).unwrap();

        assert!(runtime.world().resource::<ChangedWindowIds>().0.is_empty());

        runtime
            .with_driver_scope(|scope| {
                push_window_driver_event(
                    scope,
                    WindowEvent::Resized {
                        window_id: WindowId::PRIMARY,
                        resolution: WindowResolution::new(640, 480),
                    },
                )
            })
            .map(|outcome| {
                assert!(outcome.post_operation_fault.is_none());
                outcome.output
            })
            .unwrap()
            .unwrap();
        runtime.drive(Duration::ZERO).unwrap();

        assert_eq!(
            runtime.world().resource::<ChangedWindowIds>().0,
            [WindowId::PRIMARY]
        );
        runtime
            .with_driver_scope(|scope| {
                scope.apply_command(clear_changed_window_ids);
                push_window_driver_event(
                    scope,
                    WindowEvent::Resized {
                        window_id: WindowId::PRIMARY,
                        resolution: WindowResolution::new(640, 480),
                    },
                )
            })
            .map(|outcome| {
                assert!(outcome.post_operation_fault.is_none());
                outcome.output
            })
            .unwrap()
            .unwrap();
        runtime.drive(Duration::ZERO).unwrap();
        assert!(runtime.world().resource::<ChangedWindowIds>().0.is_empty());

        let secondary = runtime
            .world()
            .iter_entities()
            .filter_map(|entity| entity.get::<Window>())
            .find(|window| window.id == secondary_id);
        assert!(secondary.is_some());
    }

    fn cancel_primary_close(mut close_requests: ResMut<WindowCloseRequests>) {
        close_requests.cancel(WindowId::PRIMARY);
    }

    #[test]
    fn close_request_can_be_cancelled_before_last_stage_exit_request() {
        let mut app = App::new();
        app.add_plugin(WindowPlugin::default()).unwrap();
        app.add_systems(CoreStage::Update, cancel_primary_close)
            .expect("app should accept systems");
        push_window_event(
            app.world_mut().expect("app should allow world mutation"),
            WindowEvent::CloseRequested {
                window_id: WindowId::PRIMARY,
            },
        );

        let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
        let outcome = runtime.drive(std::time::Duration::ZERO).unwrap();

        assert_eq!(outcome.frame().unwrap().exit, None);
        assert!(
            !runtime
                .world()
                .resource::<WindowCloseRequests>()
                .is_requested(WindowId::PRIMARY)
        );
        assert!(
            runtime
                .world()
                .resource::<WindowEvents>()
                .as_slice()
                .is_empty()
        );
        runtime.finish().unwrap();
    }

    #[test]
    fn uncancelled_close_request_becomes_app_exit_request() {
        let mut app = App::new();
        app.add_plugin(WindowPlugin::default()).unwrap();
        push_window_event(
            app.world_mut().expect("app should allow world mutation"),
            WindowEvent::CloseRequested {
                window_id: WindowId::PRIMARY,
            },
        );

        let mut runtime = nara_app::RuntimeInstance::start(app).unwrap();
        let outcome = runtime.drive(std::time::Duration::ZERO).unwrap();

        assert_eq!(
            outcome.frame().unwrap().exit,
            Some(nara_app::AppExit::Requested)
        );
        assert!(
            runtime
                .world()
                .resource::<WindowEvents>()
                .as_slice()
                .is_empty()
        );
        runtime.finish().unwrap();
    }

    #[test]
    fn backend_handle_registry_starts_empty() {
        let handles = backend::BackendWindowHandles::default();

        assert!(!handles.is_registered(WindowId::PRIMARY));
    }

    #[test]
    fn cloned_backend_handles_share_one_authority_registry() {
        let handles = backend::BackendWindowHandles::default();
        let clone = handles.clone();
        let independent = backend::BackendWindowHandles::default();

        assert!(handles.shares_authority_with(&clone));
        assert!(!handles.shares_authority_with(&independent));
    }
}

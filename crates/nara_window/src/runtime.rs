use nara_app::{
    App, AppExitRequests, CoreStage, Plugin, PluginError, RuntimeDriverScope, RuntimeState,
    RuntimeWorldAccessError,
};
use nara_ecs::{
    Messages, Query, ResMut, Resource, World,
    schedule::{IntoScheduleConfigs, SystemSet},
};

use crate::{
    CursorGrabMode, FileDropEvent, LifecycleEvent as Fact, LifecycleStateMachine, Monitors,
    PresentMode, PrimaryWindow, PrimaryWindowId, SoftKeyboardInset, SoftKeyboardInsetEvent, Window,
    WindowCloseRequests, WindowEvent, WindowEvents, WindowGeneration, WindowId, WindowLevel,
    WindowMode, WindowResolution, WindowSafeAreaInsets, backend,
};

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, SystemSet)]
pub enum WindowSet {
    ApplyEvents,
    FlushAccessibility,
}

pub(crate) const MAX_PENDING_WINDOW_EVENTS: usize = 4_096;

// Keep driver work queued until First, including across exact ticks that skip frame ingress.
#[derive(Debug, Default, Resource)]
struct PendingWindowEvents(Vec<WindowEvent>);

#[derive(Debug, Default, Resource)]
struct PendingSoftKeyboardInsetEvents(Vec<SoftKeyboardInsetEvent>);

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

/// Publish a complete host sample, including safe insets, visual viewport and
/// keyboard frame. Native stamps are allocated under the backend operation lock.
/// Logical windows use the registry's checked local revision instead.
pub fn set_window_viewport(
    world: &mut World,
    id: WindowId,
    metrics: crate::WindowViewportMetrics,
) -> Result<bool, backend::WindowTargetError> {
    use backend::WindowTargetError as Error;
    let error = |error| Error::InvalidViewport {
        window_id: id,
        error,
    };
    metrics.validate().map_err(error)?;
    let entity = world
        .iter_entities()
        .find(|e| e.get::<Window>().is_some_and(|w| w.id == id))
        .map(|e| e.id())
        .ok_or(Error::UnknownWindow { window_id: id })?;
    let changed = if let Some(handles) = world
        .get_resource::<backend::BackendWindowHandles>()
        .filter(|h| h.is_registered(id))
    {
        let changed = handles.update_viewport(id, metrics)?;
        let sample = handles
            .viewport_metrics(id)
            .ok_or(Error::UnknownWindow { window_id: id })?;
        world
            .get_resource_or_init::<crate::WindowViewportRegistry>()
            .install_native(id, sample);
        changed
    } else {
        let mut registry = world.get_resource_or_init::<crate::WindowViewportRegistry>();
        let old = registry.get(id).map(|m| m.geometry_revision);
        Some(registry.publish(id, metrics).map_err(error)?) != old
    };
    sync_window_lifecycle(world, id)?;
    if changed {
        let mut window = world.get_mut::<Window>(entity).unwrap();
        if window.resolution != metrics.resolution {
            window.resolution = metrics.resolution;
        }
        world
            .entity_mut(entity)
            .remove::<backend::PresentedWindowIme>();
    }
    Ok(changed)
}

/// Updates the component immediately and publishes changes at the next `First`.
/// A full queue leaves the component unchanged. Hidden keyboards use the default
/// inset, independently of the window's persistent safe area.
pub fn set_soft_keyboard_inset(
    world: &mut World,
    window_id: WindowId,
    inset: SoftKeyboardInset,
) -> Result<bool, backend::WindowTargetError> {
    if !inset.is_valid() {
        return Err(backend::WindowTargetError::InvalidKeyboardInset { window_id });
    }
    let full = world
        .get_resource::<PendingSoftKeyboardInsetEvents>()
        .is_some_and(|pending| pending.0.len() >= MAX_PENDING_WINDOW_EVENTS);
    let mut query = world.query::<(&Window, &mut SoftKeyboardInset)>();
    let (window, current) = query
        .iter_mut(world)
        .find(|(window, _)| window.id == window_id)
        .ok_or(backend::WindowTargetError::UnknownWindow { window_id })?;
    if *current == inset {
        return Ok(false);
    }
    if full {
        return Err(backend::WindowTargetError::KeyboardInsetQueueFull { window_id });
    }
    let resolution = window.resolution;
    let mut metrics = world
        .get_resource::<backend::BackendWindowHandles>()
        .and_then(|h| h.viewport_metrics(window_id))
        .or_else(|| {
            world
                .get_resource::<crate::WindowViewportRegistry>()?
                .get(window_id)
                .copied()
        })
        .unwrap_or(
            crate::WindowViewportMetrics::from_resolution(resolution, 0).map_err(|error| {
                backend::WindowTargetError::InvalidViewport { window_id, error }
            })?,
        );
    let max = metrics.screen_rect().max;
    let frame = inset.visible.then(|| {
        inset.occluded_rect_logical.map_or_else(
            || crate::WindowLogicalRect {
                min: [0., max[1] - f64::from(inset.occluded_bottom_logical)],
                max,
            },
            crate::WindowLogicalRect::from,
        )
    });
    metrics = metrics.with_keyboard(
        if inset.visible {
            crate::KeyboardOcclusionMode::Overlay
        } else {
            crate::KeyboardOcclusionMode::Hidden
        },
        frame,
    );
    set_window_viewport(world, window_id, metrics)?;
    *query
        .iter_mut(world)
        .find(|(window, _)| window.id == window_id)
        .unwrap()
        .1 = inset;
    world
        .get_resource_or_init::<PendingSoftKeyboardInsetEvents>()
        .0
        .push(SoftKeyboardInsetEvent { window_id, inset });
    Ok(true)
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
    let mut geometry = None;
    for mut window in query.iter_mut(world) {
        if window_event_changes_window(&window, event) {
            let before = window.resolution;
            apply_window_event_to_window(&mut window, event);
            if before != window.resolution {
                geometry = Some(window.resolution);
            }
        }
    }
    // Logical windows may receive A -> B -> A between two extraction passes.
    // Preserve each edge just as the native surface authority does.
    if let Some(resolution) = geometry
        && !world
            .get_resource::<backend::BackendWindowHandles>()
            .is_some_and(|h| h.is_registered(window_id))
    {
        let metrics = world
            .get_resource::<crate::WindowViewportRegistry>()
            .and_then(|r| r.get(window_id))
            .map(|m| m.with_resolution(resolution))
            .or_else(|| crate::WindowViewportMetrics::from_resolution(resolution, 0).ok());
        if let Some(metrics) = metrics {
            let _ = set_window_viewport(world, window_id, metrics);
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
        WindowEvent::SurfaceDetached { .. }
        | WindowEvent::SurfaceReattached { .. }
        | WindowEvent::Created { .. }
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
        WindowEvent::SurfaceDetached { .. }
        | WindowEvent::SurfaceReattached { .. }
        | WindowEvent::Created { .. }
        | WindowEvent::Occluded { .. }
        | WindowEvent::CloseRequested { .. }
        | WindowEvent::Closed { .. }
        | WindowEvent::RedrawRequested { .. } => {}
    }
}

fn update_surface_lifecycle(
    world: &mut World,
    event: &WindowEvent,
) -> Result<(), backend::WindowTargetError> {
    let id = event.window_id();
    if matches!(
        event,
        WindowEvent::CloseRequested { .. } | WindowEvent::RedrawRequested { .. }
    ) {
        return Ok(());
    }
    if let Some(handles) = world.get_resource::<backend::BackendWindowHandles>()
        && let Some(current) = handles.surface_lifecycle(id)
    {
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
    }
    if matches!(event, WindowEvent::Created { .. })
        && let Some(m) = world.get_resource::<LifecycleStateMachine>()
        && !world
            .get_resource::<backend::BackendWindowHandles>()
            .is_some_and(|h| h.is_registered(id))
        && m.window(id).is_some_and(|w| w.closing)
    {
        m.record(Fact::WindowCreated {
            window: id,
            generation: WindowGeneration::allocate()?,
        })?;
    }
    sync_window_lifecycle(world, id)?;
    if let Some(machine) = world.get_resource::<LifecycleStateMachine>()
        && let Some(state) = machine.window(id)
        && !state.closing
    {
        let fact = match *event {
            WindowEvent::Focused { focused, .. } => Fact::FocusChanged {
                window: id,
                focused,
            },
            WindowEvent::Occluded { occluded, .. } => Fact::OcclusionChanged {
                window: id,
                occluded,
            },
            WindowEvent::Closed { .. } => Fact::WindowCloseCommitted {
                window: id,
                generation: state.generation,
            },
            _ => return Ok(()),
        };
        machine.record(fact)?;
    }
    Ok(())
}

/// Publish the backend sample immediately, including while simulation is paused.
pub fn sync_window_lifecycle(
    world: &mut World,
    id: WindowId,
) -> Result<(), backend::WindowTargetError> {
    if !world.contains_resource::<LifecycleStateMachine>() {
        return Ok(());
    }
    let handles = world.get_resource::<backend::BackendWindowHandles>();
    let native = handles.and_then(|h| h.window_generation(id));
    let metrics = handles.and_then(|h| h.viewport_metrics(id));
    if let Some(sample) = metrics {
        world
            .get_resource_or_init::<crate::WindowViewportRegistry>()
            .install_native(id, sample);
    }
    let sample = metrics.or_else(|| {
        world
            .get_resource::<crate::WindowViewportRegistry>()?
            .get(id)
            .copied()
    });
    let status = world
        .get_resource::<nara_app::RuntimeFrameStatus>()
        .copied();
    let mut machine = world.resource_mut::<LifecycleStateMachine>();
    if let Some(status) = status {
        machine.set_frame_position(status.frame, status.fixed_tick);
    }
    machine.sync_window(id, native, sample)?;
    Ok(())
}

impl LifecycleStateMachine {
    fn sync_window(
        &mut self,
        window: WindowId,
        native: Option<WindowGeneration>,
        sample: Option<crate::WindowViewportMetrics>,
    ) -> Result<(), crate::LifecycleError> {
        if matches!(
            self.application(),
            crate::ApplicationPhase::Closing | crate::ApplicationPhase::Closed
        ) {
            return Ok(());
        }
        if self.application() == crate::ApplicationPhase::Starting {
            self.record(Fact::ApplicationResumed)?;
        }
        let mut current = self.window(window);
        if let (Some(old), Some(new)) = (current, native)
            && old.generation != new
        {
            if old.generation.get() >= new.get() {
                return Ok(());
            }
            if !old.closing {
                self.record(Fact::WindowCloseCommitted {
                    window,
                    generation: old.generation,
                })?;
            }
            current = None;
        }
        let generation = if let Some(state) = current {
            if state.closing {
                return Ok(());
            }
            state.generation
        } else {
            let generation = match native {
                Some(g) => g,
                None => WindowGeneration::allocate()?,
            };
            self.record(Fact::WindowCreated { window, generation })?;
            generation
        };
        if let Some(metrics) = sample {
            let previous = self.viewport(window);
            if previous == Some(metrics) {
                return Ok(());
            }
            let revision = metrics.geometry_revision;
            if previous.is_some_and(|old| {
                crate::WindowViewportMetrics {
                    geometry_revision: revision,
                    ..old
                } == metrics
            }) {
                self.record(Fact::GeometryInvalidated {
                    window,
                    generation,
                    revision,
                })?;
            } else {
                self.record(Fact::ViewportChanged {
                    window,
                    generation,
                    metrics,
                })?;
            }
        }
        Ok(())
    }
}

fn valid_event_geometry(event: &WindowEvent) -> bool {
    !matches!(event, WindowEvent::Resized { resolution, .. } if !resolution.safe_area_insets.is_valid())
}

/// Applies and publishes an event immediately, including before plugin registration.
pub fn push_window_event(world: &mut World, event: WindowEvent) {
    if !valid_event_geometry(&event) {
        return;
    }
    world.init_resource::<WindowEvents>();
    world.init_resource::<Messages<WindowEvent>>();
    apply_window_event(world, &event);
    world
        .resource_mut::<Messages<WindowEvent>>()
        .write(event.clone());
    world.resource_mut::<WindowEvents>().record(event);
}

/// Records the host snapshot now and queues state and message delivery together for `First`.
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
        if !world.contains_resource::<Messages<WindowEvent>>() {
            return Err(RuntimeWorldAccessError::MissingResource {
                type_name: std::any::type_name::<Messages<WindowEvent>>(),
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
        world.resource_mut::<WindowEvents>().record(event);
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
    nara_app::PluginDeclaration::new(WINDOW_PLUGIN_ID, nara_app::PluginCategory::Platform)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly);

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
        app.init_resource::<LifecycleStateMachine>()?;
        crate::platform_services::install(app)?;
        app.init_resource::<crate::WindowAccessibilityState>()?
            .add_systems(
                CoreStage::First,
                crate::accessibility::poll
                    .after(WindowSet::ApplyEvents)
                    .in_set(nara_app::FrameIngress),
            )?
            .add_systems(
                CoreStage::Last,
                crate::accessibility::flush.in_set(WindowSet::FlushAccessibility),
            )?;
        app.init_resource::<WindowEvents>()?;
        app.init_resource::<crate::WindowViewportRegistry>()?;
        app.init_resource::<PendingWindowEvents>()?;
        app.init_resource::<PendingSoftKeyboardInsetEvents>()?;
        app.init_resource::<WindowCloseRequests>()?;
        app.init_resource::<Monitors>()?;
        app.add_message::<WindowEvent>()?;
        app.add_message::<SoftKeyboardInsetEvent>()?;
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
            (
                apply_pending_window_events,
                publish_soft_keyboard_insets,
                sync_viewports.after(apply_pending_window_events),
                crate::platform_services::consume.after(sync_viewports),
            )
                .in_set(WindowSet::ApplyEvents),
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

fn publish_soft_keyboard_insets(
    mut pending: ResMut<PendingSoftKeyboardInsetEvents>,
    mut messages: ResMut<Messages<SoftKeyboardInsetEvent>>,
) {
    messages.write_batch(pending.0.drain(..));
}

fn apply_pending_window_events(
    handles: nara_ecs::Res<backend::BackendWindowHandles>,
    mut events: ResMut<WindowEvents>,
    mut pending: ResMut<PendingWindowEvents>,
    mut messages: ResMut<Messages<WindowEvent>>,
    mut close_requests: ResMut<WindowCloseRequests>,
    mut resize_sync: Option<ResMut<WindowResizeSync>>,
    mut windows: Query<&mut Window>,
) {
    let surface_events = handles.take_surface_events();
    for event in &surface_events {
        events.record(event.clone());
    }
    for event in pending.0.drain(..).chain(surface_events) {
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
        messages.write(event);
    }
}

fn sync_viewports(
    handles: nara_ecs::Res<backend::BackendWindowHandles>,
    windows: Query<&Window>,
    mut viewports: ResMut<crate::WindowViewportRegistry>,
    mut machine: ResMut<LifecycleStateMachine>,
    status: nara_ecs::Res<nara_app::RuntimeFrameStatus>,
) -> nara_ecs::SystemResult {
    viewports.sync(&windows, &handles);
    machine.set_frame_position(status.frame, status.fixed_tick);
    for window in &windows {
        let id = window.id;
        machine.sync_window(
            id,
            handles.window_generation(id),
            viewports.get(id).copied(),
        )?;
        if machine
            .window(id)
            .is_some_and(|w| !w.closing && w.focused != window.focused)
        {
            machine.record(Fact::FocusChanged {
                window: id,
                focused: window.focused,
            })?;
        }
    }
    Ok(())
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
#[path = "../tests/unit/runtime.rs"]
pub(crate) mod tests;

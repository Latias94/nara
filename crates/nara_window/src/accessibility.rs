use crate::{WindowEvent, WindowId};
use nara_ecs::{NonSend, ResMut, Resource, World, bevy_ecs::message::MessageReader};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowAccessibilityAction {
    Focus,
    Click,
    Collapse,
    Expand,
    Increment,
    Decrement,
    SetValue(String),
    ScrollIntoView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowAccessibilityEvent {
    pub window: WindowId,
    pub node_id: u64,
    pub action: WindowAccessibilityAction,
}

/// Each new consumer needs a complete tree, including reconnections within one frame.
#[derive(Default, Resource)]
pub struct WindowAccessibilityState {
    active: BTreeMap<WindowId, u64>,
    generation: u64,
    pending: Vec<WindowAccessibilityEvent>,
}
impl WindowAccessibilityState {
    pub fn set_active(&mut self, window: WindowId, active: bool) {
        if !active {
            self.active.remove(&window);
            self.pending.retain(|e| e.window != window);
        } else if !self.is_active(window) {
            self.generation = self.generation.wrapping_add(1);
            self.active.insert(window, self.generation);
        }
    }
    pub fn is_active(&self, window: WindowId) -> bool {
        self.active.contains_key(&window)
    }
    pub fn active_windows(&self) -> impl ExactSizeIterator<Item = (WindowId, u64)> + '_ {
        self.active
            .iter()
            .map(|(&id, &generation)| (id, generation))
    }
    pub fn generation(&self, window: WindowId) -> Option<u64> {
        self.active.get(&window).copied()
    }
    /// Ignore requests racing a disconnect and bound backlog while frame ingress is paused.
    pub fn push(&mut self, event: WindowAccessibilityEvent) -> bool {
        if !self.is_active(event.window)
            || self.pending.len() >= crate::runtime::MAX_PENDING_WINDOW_EVENTS
        {
            return false;
        }
        self.pending.push(event);
        true
    }
    pub fn drain(&mut self) -> impl Iterator<Item = WindowAccessibilityEvent> + '_ {
        self.pending.drain(..)
    }
    /// Pair requests with the consumer generation whose published addresses they target.
    pub fn drain_current(&mut self) -> impl Iterator<Item = (u64, WindowAccessibilityEvent)> + '_ {
        self.pending
            .drain(..)
            .filter_map(|event| Some((*self.active.get(&event.window)?, event)))
    }
}

/// Main-thread adapter. OS callbacks can enqueue requests and wake a waiting event loop.
/// Only an explicit consumer request in poll should activate a window. Focus is independent.
pub trait WindowAccessibilityHost: 'static {
    fn created(
        &self,
        _window: WindowId,
        _handle: &dyn raw_window_handle::HasWindowHandle,
        _request_frame: Box<dyn Fn() + Send + Sync>,
    ) {
    }
    fn resumed(&self, _window: WindowId, _resumed: bool) {}
    fn focused(&self, _window: WindowId, _focused: bool) {}
    fn closed(&self, _window: WindowId) {}
    fn poll(&self, state: &mut WindowAccessibilityState);
    /// Read framework-specific update resources after the last UI projection of this frame.
    fn flush(&self, world: &World);
}

pub(crate) struct Host(pub(crate) Box<dyn WindowAccessibilityHost>);

/// Install before starting the window runner. The adapter may own thread-affine OS objects.
pub fn register_accessibility_host(world: &mut World, host: impl WindowAccessibilityHost) {
    world.insert_non_send(Host(Box::new(host)));
    let mut state = world.get_resource_or_init::<WindowAccessibilityState>();
    state.pending.clear();
    state.active.clear();
}

pub(crate) fn poll(
    host: Option<NonSend<Host>>,
    mut state: ResMut<WindowAccessibilityState>,
    mut events: MessageReader<WindowEvent>,
) {
    for event in events.read() {
        match *event {
            WindowEvent::Focused { window_id, focused } => {
                if let Some(host) = &host {
                    host.0.focused(window_id, focused);
                }
            }
            WindowEvent::Closed { window_id } => {
                state.set_active(window_id, false);
                if let Some(host) = &host {
                    host.0.closed(window_id);
                }
            }
            _ => {}
        }
    }
    if let Some(host) = host {
        host.0.poll(&mut state);
    }
}
pub(crate) fn flush(world: &mut World) {
    if let Some(host) = world.get_non_send::<Host>() {
        host.0.flush(world);
    }
}

#[test]
fn disconnected_windows_reject_actions_and_reconnect_with_fresh_generation() {
    let mut state = WindowAccessibilityState::default();
    let a = WindowId::PRIMARY;
    let b = WindowId::new(2);
    let click = |window| WindowAccessibilityEvent {
        window,
        node_id: 7,
        action: WindowAccessibilityAction::Click,
    };
    assert!(!state.push(click(a)));
    state.set_active(a, true);
    state.set_active(b, true);
    let initial = state.generation(a);
    state.set_active(a, true);
    assert_eq!(initial, state.generation(a));
    assert!(state.push(click(a)));
    assert!(state.push(click(b)));
    state.set_active(a, false);
    state.set_active(a, true);
    assert_ne!(initial, state.generation(a));
    assert_eq!(state.drain().collect::<Vec<_>>(), [click(b)]);
}

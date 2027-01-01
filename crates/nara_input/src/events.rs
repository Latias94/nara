pub use nara_core::InputSeatId;
use nara_core::Vec2;
use nara_ecs::{Message, Resource};

use crate::{GamepadInputKind, ImeEventKind, KeyCode, MouseWheelUnit, TouchPhase};

macro_rules! input_id {
    ($(#[$doc:meta])* $name:ident($inner:ty), $default:ident) => {
        $(#[$doc])*
        #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
        pub struct $name($inner);

        impl $name {
            pub const $default: Self = Self(0);

            #[must_use]
            pub const fn new(value: $inner) -> Self {
                Self(value)
            }

            #[must_use]
            pub const fn get(self) -> $inner {
                self.0
            }
        }
    };
}

input_id!(
    /// A window identifier supplied by the native host or a headless producer.
    InputWindowId(u64),
    UNSPECIFIED
);
input_id!(
    /// A pointer slot within a window and seat.
    InputPointerId(u32),
    PRIMARY
);

impl InputWindowId {
    /// The first window in the standalone Winit runner.
    pub const PRIMARY: Self = Self(1);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Other(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonTransitionPhase {
    Pressed,
    Released,
}

/// A window-wide change. Focus loss and retirement release controls for every seat on the window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputWindowEvent {
    ApplicationSuspended,
    ViewportMetricsChanged {
        geometry_revision: u64,
        logical_width: f32,
        logical_height: f32,
        usable_min: [f32; 2],
        usable_max: [f32; 2],
    },
    Focused(bool),
    Resized {
        logical_size: Vec2,
    },
    ScaleFactorChanged {
        scale_factor: f64,
    },
    CloseRequested,
    SurfaceRetired,
}

/// Keyboard-layout context supplied by an ordered input producer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardContext {
    /// The physical key in this edge acts as the layout's AltGraph modifier.
    AltGraph,
    /// This text immediately follows a press for the same native keyboard event.
    TextFromPress(KeyCode),
}

/// A direct input message. Producers write these in arrival order before input projection.
/// Pointer positions and pixel wheel deltas use logical window coordinates.
#[derive(Debug, Clone, PartialEq, Message)]
pub struct InputEdge {
    pub window: InputWindowId,
    pub seat: InputSeatId,
    pub kind: InputEdgeKind,
    /// Optional layout information for the accompanying key or text edge.
    pub keyboard_context: Option<KeyboardContext>,
    pub correlation: Option<crate::InputCorrelationId>,
}

impl InputEdge {
    #[must_use]
    pub const fn new(window: InputWindowId, seat: InputSeatId, kind: InputEdgeKind) -> Self {
        Self {
            window,
            seat,
            kind,
            keyboard_context: None,
            correlation: None,
        }
    }

    #[must_use]
    pub const fn with_correlation(mut self, id: crate::InputCorrelationId) -> Self {
        self.correlation = Some(id);
        self
    }

    #[must_use]
    pub const fn primary(kind: InputEdgeKind) -> Self {
        Self::new(InputWindowId::UNSPECIFIED, InputSeatId::PRIMARY, kind)
    }

    #[must_use]
    pub const fn with_keyboard_context(mut self, context: KeyboardContext) -> Self {
        self.keyboard_context = Some(context);
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputEdgeKind {
    Key {
        key: KeyCode,
        phase: ButtonTransitionPhase,
    },
    PointerMoved {
        pointer: InputPointerId,
        position: Vec2,
    },
    /// Unaccelerated relative pointer motion delta (typically from OS raw mouse input).
    /// Continues delivering deltas while the window cursor is locked at a point.
    MouseMotion {
        pointer: InputPointerId,
        delta: Vec2,
    },
    PointerLeft {
        pointer: InputPointerId,
    },
    PointerCaptureLost {
        pointer: InputPointerId,
    },
    PointerButton {
        pointer: InputPointerId,
        button: MouseButton,
        phase: ButtonTransitionPhase,
        position: Option<Vec2>,
    },
    Wheel {
        pointer: InputPointerId,
        delta: Vec2,
        unit: MouseWheelUnit,
        phase: TouchPhase,
        position: Option<Vec2>,
    },
    Window(InputWindowEvent),
    Text(String),
    Ime(ImeEventKind),
    Touch {
        id: u64,
        phase: TouchPhase,
        position: Vec2,
        force: Option<f32>,
    },
    Gamepad {
        gamepad: u64,
        kind: GamepadInputKind,
    },
}

/// Projected edges for the current app frame, ordered across devices. Available from
/// [`crate::InputSet::RouteUi`] through frame cleanup. Copy any data needed beyond that frame.
#[derive(Debug, Default, Resource)]
pub struct InputFrame {
    pub(crate) edges: Vec<InputEdge>,
    pub(crate) consumed: Vec<bool>,
    pub(crate) pointer_deltas: Vec<(usize, crate::axis::Motion)>,
    pub(crate) projected: bool,
    pub(crate) captured: bool,
    pub(crate) owners: Vec<crate::InputConsumptionOwner>,
    pub(crate) navigation: Vec<Option<(crate::NavigationSample, usize)>>,
    pub(crate) event_ids: Vec<u64>,
    pub(crate) resolved: bool,
    pub(crate) deferred_touch: bool,
    pub(crate) touch_owners: std::collections::BTreeMap<usize, crate::TouchOwner>,
    pub(crate) virtual_samples:
        std::collections::BTreeMap<usize, crate::virtual_controls::VirtualSample>,
}

impl InputFrame {
    /// The UI router will arbitrate the entire batch at the world routing boundary.
    pub fn defer_touch_routing(&mut self) {
        self.deferred_touch = true;
    }
    pub fn touch_owner(&self, index: usize) -> Option<crate::TouchOwner> {
        self.touch_owners.get(&index).copied()
    }
    #[must_use]
    pub fn edges(&self) -> &[InputEdge] {
        &self.edges
    }

    /// Whether this frame has already passed gameplay resolution.
    #[must_use]
    pub const fn is_resolved(&self) -> bool {
        self.resolved
    }

    /// Prevents this frame-local edge from starting or updating a gameplay action. A release
    /// still ends gameplay input previously started by this control.
    pub fn consume(&mut self, index: usize) -> bool {
        self.consume_by(index, crate::InputConsumptionOwner::System)
    }
    pub fn navigation_sample(&self, index: usize) -> Option<crate::NavigationSample> {
        self.navigation.get(index)?.map(|v| v.0)
    }
    pub fn event_id(&self, index: usize) -> Option<u64> {
        self.event_ids.get(index).copied()
    }
    pub fn consume_by(&mut self, index: usize, owner: crate::InputConsumptionOwner) -> bool {
        let Some(consumed) = self.consumed.get_mut(index).filter(|_| !self.resolved) else {
            return false;
        };
        if *consumed {
            return false;
        }
        *consumed = true;
        self.owners[index] = owner;
        true
    }

    #[must_use]
    pub fn is_consumed(&self, index: usize) -> bool {
        self.consumed.get(index).copied().unwrap_or(false)
    }

    pub(crate) fn pointer_delta(&self, index: usize) -> crate::axis::Motion {
        self.pointer_deltas
            .binary_search_by_key(&index, |&(edge, _)| edge)
            .map_or(crate::axis::Motion::ZERO, |slot| {
                self.pointer_deltas[slot].1
            })
    }

    pub(crate) fn clear(&mut self) {
        self.edges.clear();
        self.virtual_samples.clear();
        self.touch_owners.clear();
        self.deferred_touch = false;
        self.consumed.clear();
        self.pointer_deltas.clear();
        self.projected = false;
        self.captured = false;
        self.navigation.clear();
        self.owners.clear();
        self.event_ids.clear();
        self.resolved = false;
    }
}

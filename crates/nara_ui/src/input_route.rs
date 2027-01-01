use std::{collections::BTreeMap, time::Duration};

use fret_core::{
    InputEvent, InputResponse, PointerButton, PointerId, Utf16Range,
    input::CursorIcon as FretCursor,
};
use nara_core::Vec2;
use nara_ecs::Resource;
use nara_input::{
    ButtonTransitionPhase::{Pressed, Released},
    ImeEventKind, InputEdge, InputEdgeKind, InputPointerId, InputSeatId, InputWindowEvent, KeyCode,
    KeyboardContext, TouchPhase,
};
use nara_window::{WindowCursorHint, WindowId};

use crate::{UiDocument, surface::ScreenReceipt};

type RoutePresentation = (WindowId, Option<ScreenReceipt>);

mod convert;
mod navigation;

use convert::pointer_button;
pub(crate) use convert::{ModifierState, cursor_hint, haptic_pulse, mouse_button, wheel_delta};
pub(crate) use navigation::{NavigationInput, NavigationRoute};

/// Real-time repeat cadence for held directional controls and Backspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub struct UiNavigationRepeatSettings {
    pub initial_delay: Duration,
    /// A zero interval disables generated repeats.
    pub repeat_interval: Duration,
}

/// Translates ordered native edges for the seat of a presented Fret surface.
#[derive(Default, Resource)]
pub(crate) struct RouteState {
    presentation: Option<RoutePresentation>,
    seat: InputSeatId,
    focused: bool,
    retired: bool,
    stale_presentation: Option<RoutePresentation>,
    geometry_valid: bool,
    mouse: Option<Vec2>,
    touches: BTreeMap<u64, Vec2>,
    modifiers: ModifierState,
    last_key_accepts_text: Option<(KeyCode, bool)>,
    cursor: Option<WindowCursorHint>,
    last_cursor: WindowCursorHint,
}

pub(crate) fn retired_before_receipt(
    edge: &InputEdge,
    current: Option<nara_window::WindowPresentationStamp>,
) -> bool {
    matches!(
        edge.kind,
        InputEdgeKind::Window(InputWindowEvent::SurfaceRetired)
    ) && edge.correlation.zip(current).is_some_and(|(old, receipt)| {
        old.0 < receipt.surface.binding.get() && edge.window.get() == receipt.surface.window.get()
    })
}

impl RouteState {
    pub(crate) fn forget_touch(&mut self, id: u64) {
        self.touches.remove(&id);
    }
    /// Resets native state on a surface, window, or seat rebind. The caller owns focus delivery
    /// to the affected trees and clears the previous window's cursor hint.
    pub(crate) fn reset(&mut self, seat: InputSeatId, focused: bool) {
        *self = Self {
            seat,
            focused,
            ..Self::default()
        };
    }

    pub(crate) fn restore_endpoint(&mut self, native: bool) -> bool {
        if !self.retired || self.stale_presentation.is_some() {
            return false;
        }
        self.retired = false;
        self.focused = native;
        native
    }
    pub(crate) fn endpoint_available(&self) -> bool {
        !self.retired
    }

    pub(crate) fn begin_batch(&mut self, presented: RoutePresentation) {
        self.geometry_valid = true;
        self.presentation = Some(presented);
        self.stale_presentation = self.stale_presentation.filter(|stale| *stale == presented);
        // Winit submits a key press and its optional text in the same input batch.
        self.last_key_accepts_text = None;
    }

    pub(crate) fn invalidate_geometry(
        &mut self,
        window: WindowId,
        mut dispatch: impl FnMut(InputEvent),
    ) {
        self.presentation.get_or_insert((window, None));
        if std::mem::take(&mut self.geometry_valid) {
            self.clear_mouse();
            dispatch(InputEvent::PointerCancel {
                id: PointerId::Mouse,
            });
            for id in std::mem::take(&mut self.touches).into_keys() {
                dispatch(InputEvent::PointerCancel {
                    id: PointerId::Touch(id),
                });
            }
        }
    }

    /// Pass the button that owns the current Fret mouse capture or drag when routing buttons.
    pub(crate) fn route_edge(
        &mut self,
        edge: &InputEdge,
        consumed: bool,
        pressed_button: Option<PointerButton>,
        mut dispatch: impl FnMut(InputEvent, Option<u64>) -> (InputResponse, FretCursor),
    ) -> bool {
        let Some(presented @ (window, _)) = self.presentation else {
            return false;
        };
        if edge.window.get() != window.get()
            && !matches!(
                edge.kind,
                InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended)
            )
        {
            return false;
        }
        if let InputEdgeKind::Window(event) = edge.kind {
            self.last_key_accepts_text = None;
            if self.geometry_valid
                && retired_before_receipt(edge, presented.1.and_then(|r| r.native))
            {
                self.clear_mouse();
                self.touches.clear();
                self.modifiers.clear_held();
                dispatch(InputEvent::WindowFocus(false), None);
                if self.focused {
                    dispatch(InputEvent::WindowFocus(true), None);
                }
                return false;
            }
            match event {
                InputWindowEvent::Focused(true) => {
                    self.focused = true;
                    if !self.retired {
                        dispatch(InputEvent::WindowFocus(true), None);
                    }
                }
                InputWindowEvent::ApplicationSuspended
                | InputWindowEvent::Focused(false)
                | InputWindowEvent::CloseRequested
                | InputWindowEvent::SurfaceRetired => {
                    if !matches!(event, InputWindowEvent::Focused(false)) {
                        self.stale_presentation = Some(presented);
                    }
                    if matches!(
                        event,
                        InputWindowEvent::SurfaceRetired | InputWindowEvent::ApplicationSuspended
                    ) {
                        self.retired = true;
                        self.geometry_valid = false;
                    } else {
                        self.focused = false;
                    }
                    self.clear_mouse();
                    self.touches.clear();
                    self.modifiers.clear_held();
                    dispatch(InputEvent::WindowFocus(false), None);
                }
                InputWindowEvent::ViewportMetricsChanged { .. }
                | InputWindowEvent::Resized { .. }
                | InputWindowEvent::ScaleFactorChanged { .. } => {
                    self.stale_presentation = Some(presented);
                    self.clear_mouse();
                    dispatch(
                        InputEvent::PointerCancel {
                            id: PointerId::Mouse,
                        },
                        None,
                    );
                    for (id, _) in std::mem::take(&mut self.touches) {
                        dispatch(
                            InputEvent::PointerCancel {
                                id: PointerId::Touch(id),
                            },
                            None,
                        );
                    }
                }
            }
            return false;
        }
        if self.retired || !self.focused || edge.seat != self.seat {
            return false;
        }

        // Reject malformed samples before consumed events can clear hover or paired text.
        if !self.valid_pointer_sample(&edge.kind, consumed) {
            return false;
        }
        let previous_key_accepts_text = self.last_key_accepts_text.take();
        if matches!(edge.kind, InputEdgeKind::Text(_))
            && let Some(KeyboardContext::TextFromPress(key)) = edge.keyboard_context
            && previous_key_accepts_text == Some((key, false))
        {
            return false;
        }
        let pressed_key = match edge.kind {
            InputEdgeKind::Key {
                key,
                phase: Pressed,
            } => Some(key),
            _ => None,
        };
        let current = self.stale_presentation != Some(presented);
        if !self.geometry_valid
            && matches!(
                edge.kind,
                InputEdgeKind::PointerMoved { .. }
                    | InputEdgeKind::PointerButton { .. }
                    | InputEdgeKind::Touch { .. }
                    | InputEdgeKind::Wheel { .. }
            )
        {
            return false;
        }
        let Some(event) = self.translate(edge, consumed, current, pressed_button) else {
            if consumed {
                self.last_key_accepts_text = pressed_key.map(|key| (key, false));
                if self.mouse.is_some()
                    && matches!(edge.kind, InputEdgeKind::PointerMoved { pointer, .. } if pointer == InputPointerId::PRIMARY)
                {
                    self.clear_mouse();
                    dispatch(
                        InputEvent::PointerLeave {
                            id: PointerId::Mouse,
                        },
                        None,
                    );
                }
            }
            return false;
        };
        let mouse_response = matches!(
            event,
            InputEvent::PointerMove { id, .. }
            | InputEvent::PointerDown { id, .. }
            | InputEvent::PointerUp { id, .. }
            | InputEvent::Wheel { id, .. } if id == PointerId::Mouse
        );
        let gamepad = match edge.kind {
            InputEdgeKind::Gamepad { gamepad, .. } => Some(gamepad),
            _ => None,
        };
        let (response, cursor) = dispatch(event, gamepad);
        self.last_key_accepts_text = pressed_key.map(|key| (key, response.accepts_text));
        if mouse_response {
            self.set_cursor(cursor_hint(cursor));
        }
        response.consumed
    }

    pub(crate) fn take_cursor(&mut self) -> Option<WindowCursorHint> {
        self.cursor.take()
    }

    pub(crate) fn cursor(&self) -> WindowCursorHint {
        self.last_cursor
    }

    pub(crate) fn hovered(&self, document: &UiDocument) -> bool {
        self.focused
            && self.geometry_valid
            && self.stale_presentation != self.presentation
            && self.mouse.iter().chain(self.touches.values()).any(|point| {
                document
                    .tree()
                    .hit_test(document.root(), point.to_array())
                    .is_some()
            })
    }

    pub(crate) fn capturing(&self, document: &UiDocument) -> bool {
        document.captures_pointer(PointerId::Mouse)
            || self
                .touches
                .keys()
                .any(|&id| document.captures_pointer(PointerId::Touch(id)))
    }

    pub(crate) fn observe_key(&mut self, edge: &InputEdge, consumed: bool) {
        if self.focused
            && !self.retired
            && self.seat == edge.seat
            && self
                .presentation
                .is_some_and(|(window, _)| window.get() == edge.window.get())
            && let InputEdgeKind::Key { key, phase } = edge.kind
        {
            self.modifiers.update(
                key,
                phase,
                edge.keyboard_context == Some(KeyboardContext::AltGraph),
                consumed,
            );
        }
    }

    fn set_cursor(&mut self, cursor: WindowCursorHint) {
        self.last_cursor = cursor;
        self.cursor = Some(cursor);
    }

    fn clear_mouse(&mut self) {
        self.mouse = None;
        self.set_cursor(WindowCursorHint::Inherit);
    }

    fn valid_pointer_sample(&self, kind: &InputEdgeKind, consumed: bool) -> bool {
        match *kind {
            InputEdgeKind::PointerMoved { position, .. } => {
                position.is_finite()
                    && self
                        .mouse
                        .is_none_or(|previous| (position - previous).is_finite())
            }
            InputEdgeKind::PointerButton {
                phase, position, ..
            } => (consumed && phase == Released) || position.is_none_or(Vec2::is_finite),
            InputEdgeKind::Wheel {
                position,
                delta,
                unit,
                ..
            } => {
                position.is_none_or(Vec2::is_finite)
                    && wheel_delta(delta, unit).into_iter().all(f32::is_finite)
            }
            InputEdgeKind::Touch {
                id,
                position,
                phase,
                ..
            } => {
                phase == TouchPhase::Cancelled
                    || (consumed && phase == TouchPhase::Ended)
                    || (position.is_finite()
                        && (phase != TouchPhase::Moved
                            || self
                                .touches
                                .get(&id)
                                .is_none_or(|previous| (position - *previous).is_finite())))
            }
            _ => true,
        }
    }

    fn translate(
        &mut self,
        edge: &InputEdge,
        consumed: bool,
        current: bool,
        pressed_button: Option<PointerButton>,
    ) -> Option<InputEvent> {
        use InputEdgeKind::*;
        let primary = InputPointerId::PRIMARY;
        let mouse = PointerId::Mouse;
        match &edge.kind {
            PointerCaptureLost { pointer } if *pointer == primary => {
                self.clear_mouse();
                Some(InputEvent::PointerCancel { id: mouse })
            }
            Key { key, phase } => self.key_event(
                *key,
                *phase,
                matches!(edge.keyboard_context, Some(KeyboardContext::AltGraph)),
                consumed,
                current,
            ),
            PointerLeft { pointer } if *pointer == primary => {
                self.clear_mouse();
                Some(if pressed_button.is_some() {
                    InputEvent::PointerCancel { id: mouse }
                } else {
                    InputEvent::PointerLeave { id: mouse }
                })
            }
            // An unrelated chord must never end the gesture that owns the pointer.
            PointerButton {
                pointer, button, ..
            } if *pointer == primary
                && pressed_button.is_some_and(|held| held != mouse_button(*button)) =>
            {
                None
            }
            // Loss and rebinding can end a press without a usable release position.
            PointerButton {
                pointer,
                phase: Released,
                position,
                ..
            } if *pointer == primary && current && (consumed || position.is_none()) => {
                self.clear_mouse();
                Some(InputEvent::PointerCancel { id: mouse })
            }
            Touch {
                id,
                phase,
                position,
                ..
            } if current => self.touch_event(*id, *phase, *position, consumed),
            _ if consumed || !current => None,
            PointerMoved { pointer, position } if *pointer == primary => {
                let previous = self.mouse.replace(*position).unwrap_or(*position);
                Some(InputEvent::PointerMove {
                    id: mouse,
                    point: position.to_array(),
                    delta: (*position - previous).to_array(),
                })
            }
            PointerButton {
                pointer,
                button,
                phase,
                position: Some(position),
            } if *pointer == primary => {
                self.mouse = Some(*position);
                Some(pointer_button(
                    mouse,
                    mouse_button(*button),
                    *phase,
                    *position,
                ))
            }
            Wheel {
                pointer,
                delta,
                unit,
                phase,
                position: Some(position),
            } if *pointer == primary && *phase != TouchPhase::Cancelled && *delta != Vec2::ZERO => {
                self.mouse = Some(*position);
                Some(InputEvent::Wheel {
                    id: mouse,
                    point: position.to_array(),
                    delta: wheel_delta(*delta, *unit),
                    modifiers: self.modifiers.current(),
                })
            }
            Text(text) => self.text_event(text),
            Ime(ImeEventKind::Commit(text)) if !text.is_empty() => {
                Some(InputEvent::TextCommit(text.as_str().into()))
            }
            Ime(ImeEventKind::Preedit { text, cursor }) => Some(InputEvent::ImePreedit {
                text: text.as_str().into(),
                selection_utf16: cursor.and_then(|(anchor, caret)| {
                    let start = text.get(..anchor.min(caret))?.encode_utf16().count();
                    let end = text.get(..anchor.max(caret))?.encode_utf16().count();
                    Some(Utf16Range::new(start, end))
                }),
            }),
            Ime(ImeEventKind::Commit(_) | ImeEventKind::Disabled) => Some(InputEvent::ImePreedit {
                text: "".into(),
                selection_utf16: None,
            }),
            _ => None,
        }
    }

    fn touch_event(
        &mut self,
        id: u64,
        phase: TouchPhase,
        position: Vec2,
        consumed: bool,
    ) -> Option<InputEvent> {
        let pointer = PointerId::Touch(id);
        match phase {
            TouchPhase::Started if !consumed => {
                self.touches.insert(id, position);
                Some(pointer_button(
                    pointer,
                    PointerButton::Primary,
                    Pressed,
                    position,
                ))
            }
            TouchPhase::Moved if !consumed => {
                let previous = std::mem::replace(self.touches.get_mut(&id)?, position);
                Some(InputEvent::PointerMove {
                    id: pointer,
                    point: position.to_array(),
                    delta: (position - previous).to_array(),
                })
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.touches.remove(&id)?;
                Some(if consumed || phase == TouchPhase::Cancelled {
                    InputEvent::PointerCancel { id: pointer }
                } else {
                    pointer_button(pointer, PointerButton::Primary, Released, position)
                })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/input_route.rs"]
mod tests;

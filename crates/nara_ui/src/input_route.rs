use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use fret_core::{
    ActiveInputDevice, InputEvent, InputResponse, NavDirection, PointerButton, PointerId,
    input::{CursorIcon as FretCursor, HapticKind, KeyCode as FretKey, KeyStroke, Modifiers},
};
use nara_core::Vec2;
use nara_ecs::Resource;
use nara_input::{
    ButtonTransitionPhase::{self, Pressed, Released},
    GamepadButton, GamepadInputKind, GamepadRumble, ImeEventKind, InputEdge, InputEdgeKind,
    InputPointerId, InputSeatId, InputWindowEvent, KeyCode, KeyboardContext, MouseButton,
    MouseWheelUnit, TouchPhase,
};
use nara_window::{CursorIcon, WindowCursorHint, WindowId};

const LOGICAL_PIXELS_PER_WHEEL_LINE: f32 = 36.0;

/// Translates ordered native edges for the seat of a presented Fret surface.
#[derive(Default, Resource)]
pub(crate) struct RouteState {
    presentation: Option<(WindowId, u64)>,
    seat: InputSeatId,
    focused: bool,
    stale_presentation: Option<(WindowId, u64)>,
    mouse: Option<Vec2>,
    touches: BTreeMap<u64, Vec2>,
    modifiers: [bool; 8],
    alt_graph_keys: BTreeSet<KeyCode>,
    last_key_accepts_text: Option<(KeyCode, bool)>,
    cursor: Option<WindowCursorHint>,
    last_cursor: WindowCursorHint,
}

impl RouteState {
    /// Resets native state on a surface, window, or seat rebind. The caller owns focus delivery
    /// to the affected trees and clears the previous window's cursor hint.
    pub(crate) fn reset(&mut self, seat: InputSeatId, focused: bool) {
        *self = Self {
            seat,
            focused,
            ..Self::default()
        };
    }

    pub(crate) fn begin_batch(&mut self, presented: (WindowId, u64)) {
        self.presentation = Some(presented);
        self.stale_presentation = self.stale_presentation.filter(|stale| *stale == presented);
        // Winit submits a key press and its optional text in the same input batch.
        self.last_key_accepts_text = None;
    }

    /// Pass the current Fret mouse press, capture, or drag owner when routing a mouse release.
    pub(crate) fn route_edge(
        &mut self,
        edge: &InputEdge,
        consumed: bool,
        pressed_button: Option<PointerButton>,
        mut dispatch: impl FnMut(InputEvent, Option<u64>) -> InputResponse,
    ) -> bool {
        let Some(presented @ (window, _)) = self.presentation else {
            return false;
        };
        if edge.window.get() != window.get() {
            return false;
        }
        if let InputEdgeKind::Window(event) = edge.kind {
            self.last_key_accepts_text = None;
            match event {
                InputWindowEvent::Focused(true) => {
                    self.focused = true;
                    dispatch(InputEvent::WindowFocus(true), None);
                }
                InputWindowEvent::Focused(false)
                | InputWindowEvent::CloseRequested
                | InputWindowEvent::SurfaceRetired => {
                    if !matches!(event, InputWindowEvent::Focused(false)) {
                        self.stale_presentation = Some(presented);
                    }
                    self.focused = false;
                    self.clear_mouse();
                    self.touches.clear();
                    self.modifiers = [false; 8];
                    self.alt_graph_keys.clear();
                    dispatch(InputEvent::WindowFocus(false), None);
                }
                InputWindowEvent::Resized { .. } | InputWindowEvent::ScaleFactorChanged { .. } => {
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
        if !self.focused || edge.seat != self.seat {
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
        let Some(event) = self.translate(edge, consumed, current, pressed_button) else {
            if consumed {
                self.last_key_accepts_text = pressed_key.map(|key| (key, false));
                if matches!(edge.kind, InputEdgeKind::PointerMoved { pointer, .. } if pointer == InputPointerId::PRIMARY)
                {
                    self.clear_mouse();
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
        let response = dispatch(event, gamepad);
        self.last_key_accepts_text = pressed_key.map(|key| (key, response.accepts_text));
        if mouse_response {
            self.set_cursor(cursor_hint(response.cursor));
        }
        response.consumed
    }

    pub(crate) fn take_cursor(&mut self) -> Option<WindowCursorHint> {
        self.cursor.take()
    }

    pub(crate) fn cursor(&self) -> WindowCursorHint {
        self.last_cursor
    }

    fn set_cursor(&mut self, cursor: WindowCursorHint) {
        self.last_cursor = cursor;
        self.cursor = Some(cursor);
    }

    fn clear_mouse(&mut self) {
        self.mouse = None;
        self.set_cursor(WindowCursorHint::Inherit);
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
            Key { key, phase } => self.key_event(
                *key,
                *phase,
                matches!(edge.keyboard_context, Some(KeyboardContext::AltGraph)),
                consumed,
                current,
            ),
            PointerLeft { pointer } if *pointer == primary => {
                self.clear_mouse();
                Some(InputEvent::PointerCancel { id: mouse })
            }
            // Loss and rebinding can end a press without a usable release position.
            PointerButton {
                pointer,
                button,
                phase: Released,
                position,
            } if *pointer == primary && current && (consumed || position.is_none()) => {
                // Fret cancels the entire pointer, so preserve unrelated captures and drags.
                if pressed_button.is_some_and(|pressed| pressed != mouse_button(*button)) {
                    return None;
                }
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
                let [x, y] = position.to_array();
                Some(InputEvent::PointerMove {
                    id: mouse,
                    x,
                    y,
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
                let [x, y] = position.to_array();
                let factor = match unit {
                    MouseWheelUnit::Lines => LOGICAL_PIXELS_PER_WHEEL_LINE,
                    MouseWheelUnit::Pixels => 1.0,
                };
                // Nara reports the wheel direction. Fret takes a scroll offset delta.
                Some(InputEvent::Wheel {
                    id: mouse,
                    x,
                    y,
                    delta: (-*delta * factor).to_array(),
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
                    Some(start..end)
                }),
            }),
            Ime(ImeEventKind::Commit(_) | ImeEventKind::Disabled) => Some(InputEvent::ImePreedit {
                text: "".into(),
                selection_utf16: None,
            }),
            Gamepad {
                kind:
                    GamepadInputKind::Button {
                        button,
                        phase: Pressed,
                    },
                ..
            } => gamepad_event(*button),
            _ => None,
        }
    }

    fn key_event(
        &mut self,
        key: KeyCode,
        phase: ButtonTransitionPhase,
        reported_alt_graph: bool,
        consumed: bool,
        current: bool,
    ) -> Option<InputEvent> {
        let alt_graph = match phase {
            Pressed => {
                if reported_alt_graph {
                    self.alt_graph_keys.insert(key);
                }
                reported_alt_graph
            }
            Released => self.alt_graph_keys.remove(&key) || reported_alt_graph,
        };
        let modifier = modifier_index(key);
        if let Some(index) = modifier {
            self.modifiers[index] = phase == Pressed && !consumed && !alt_graph;
        }
        if consumed || !current {
            return None;
        }
        let stroke = KeyStroke {
            key: if alt_graph || modifier.is_some() {
                FretKey::Modifier
            } else {
                fret_key(key)?
            },
            modifiers: self.key_modifiers(),
        };
        Some(match phase {
            Pressed => InputEvent::KeyDown {
                stroke,
                repeat: false,
            },
            Released => InputEvent::KeyUp { stroke },
        })
    }

    fn key_modifiers(&self) -> Modifiers {
        let [
            shift_left,
            shift_right,
            ctrl_left,
            ctrl_right,
            alt_left,
            alt_right,
            meta_left,
            meta_right,
        ] = self.modifiers;
        Modifiers {
            shift: shift_left || shift_right,
            ctrl: ctrl_left || ctrl_right,
            alt: alt_left || alt_right,
            meta: meta_left || meta_right,
        }
    }

    fn text_event(&self, text: &str) -> Option<InputEvent> {
        let modifiers = self.key_modifiers();
        if modifiers.ctrl || modifiers.meta || (!cfg!(target_os = "macos") && modifiers.alt) {
            return None;
        }
        if text.chars().any(char::is_control) {
            let printable: String = text.chars().filter(|ch| !ch.is_control()).collect();
            (!printable.is_empty()).then(|| InputEvent::TextCommit(printable.into()))
        } else {
            (!text.is_empty()).then(|| InputEvent::TextCommit(text.into()))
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
                let [x, y] = position.to_array();
                Some(InputEvent::PointerMove {
                    id: pointer,
                    x,
                    y,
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

fn pointer_button(
    id: PointerId,
    button: PointerButton,
    phase: ButtonTransitionPhase,
    position: Vec2,
) -> InputEvent {
    let [x, y] = position.to_array();
    match phase {
        Pressed => InputEvent::PointerDown { id, x, y, button },
        Released => InputEvent::PointerUp { id, x, y, button },
    }
}

fn mouse_button(button: MouseButton) -> PointerButton {
    match button {
        MouseButton::Left => PointerButton::Primary,
        MouseButton::Right => PointerButton::Secondary,
        MouseButton::Middle => PointerButton::Middle,
        MouseButton::Other(id) => PointerButton::Other(id),
    }
}

fn modifier_index(key: KeyCode) -> Option<usize> {
    match key {
        KeyCode::ShiftLeft => Some(0),
        KeyCode::ShiftRight => Some(1),
        KeyCode::ControlLeft => Some(2),
        KeyCode::ControlRight => Some(3),
        KeyCode::AltLeft => Some(4),
        KeyCode::AltRight => Some(5),
        KeyCode::MetaLeft => Some(6),
        KeyCode::MetaRight => Some(7),
        _ => None,
    }
}

fn fret_key(key: KeyCode) -> Option<FretKey> {
    use KeyCode::*;
    Some(match key {
        ArrowUp => FretKey::Arrow(NavDirection::Up),
        ArrowDown => FretKey::Arrow(NavDirection::Down),
        ArrowLeft => FretKey::Arrow(NavDirection::Left),
        ArrowRight => FretKey::Arrow(NavDirection::Right),
        Tab => FretKey::Tab,
        Enter | NumpadEnter => FretKey::Enter,
        Escape => FretKey::Escape,
        Space => FretKey::Space,
        Backspace | NumpadBackspace => FretKey::Backspace,
        Delete => FretKey::Delete,
        Home => FretKey::Home,
        End => FretKey::End,
        PageUp => FretKey::PageUp,
        PageDown => FretKey::PageDown,
        Backquote => FretKey::Character("`".into()),
        Backslash => FretKey::Character("\\".into()),
        BracketLeft => FretKey::Character("[".into()),
        BracketRight => FretKey::Character("]".into()),
        Comma | NumpadComma => FretKey::Character(",".into()),
        Equal | NumpadEqual => FretKey::Character("=".into()),
        Minus | NumpadSubtract => FretKey::Character("-".into()),
        Period | NumpadDecimal => FretKey::Character(".".into()),
        Quote => FretKey::Character("'".into()),
        Semicolon => FretKey::Character(";".into()),
        Slash | NumpadDivide => FretKey::Character("/".into()),
        NumpadAdd => FretKey::Character("+".into()),
        NumpadMultiply | NumpadStar => FretKey::Character("*".into()),
        NumpadHash => FretKey::Character("#".into()),
        NumpadParenLeft => FretKey::Character("(".into()),
        NumpadParenRight => FretKey::Character(")".into()),
        // Shortcut names use physical keys. TextCommit carries the actual layout's text.
        _ => {
            let name = key.wire_name();
            if let Some(letter) = name.strip_prefix("Key") {
                FretKey::Character(letter.to_ascii_lowercase().into())
            } else if let Some(digit) = name
                .strip_prefix("Digit")
                .or_else(|| name.strip_prefix("Numpad"))
                && digit.len() == 1
            {
                FretKey::Character(digit.into())
            } else {
                FretKey::Function(name.strip_prefix('F')?.parse::<u8>().ok()?)
            }
        }
    })
}

fn gamepad_event(button: GamepadButton) -> Option<InputEvent> {
    let device = ActiveInputDevice::Gamepad;
    let direction = match button {
        GamepadButton::South => return Some(InputEvent::Confirm { device }),
        GamepadButton::East => return Some(InputEvent::Cancel { device }),
        GamepadButton::DPadUp => NavDirection::Up,
        GamepadButton::DPadDown => NavDirection::Down,
        GamepadButton::DPadLeft => NavDirection::Left,
        GamepadButton::DPadRight => NavDirection::Right,
        _ => return None,
    };
    Some(InputEvent::Navigate { direction, device })
}

fn cursor_hint(icon: FretCursor) -> WindowCursorHint {
    use WindowCursorHint::{Fallback, Inherit, Override};
    match icon {
        FretCursor::Default => Inherit,
        FretCursor::Pointer => Fallback(CursorIcon::Pointer),
        FretCursor::Text => Override(CursorIcon::Text),
        FretCursor::Crosshair => Override(CursorIcon::Crosshair),
        FretCursor::Grab => Override(CursorIcon::Grab),
        FretCursor::Grabbing => Override(CursorIcon::Grabbing),
        FretCursor::EwResize => Override(CursorIcon::EwResize),
        FretCursor::NsResize => Override(CursorIcon::NsResize),
        FretCursor::NeswResize => Override(CursorIcon::NeswResize),
        FretCursor::NwseResize => Override(CursorIcon::NwseResize),
        FretCursor::ColResize => Override(CursorIcon::ColResize),
        FretCursor::RowResize => Override(CursorIcon::RowResize),
        FretCursor::Move => Override(CursorIcon::Move),
        FretCursor::NotAllowed => Override(CursorIcon::NotAllowed),
        FretCursor::Wait => Override(CursorIcon::Wait),
        FretCursor::Progress => Override(CursorIcon::Progress),
        FretCursor::Help => Override(CursorIcon::Help),
        FretCursor::Copy => Override(CursorIcon::Copy),
        FretCursor::ZoomIn => Override(CursorIcon::ZoomIn),
        FretCursor::ZoomOut => Override(CursorIcon::ZoomOut),
    }
}

pub(crate) fn haptic_pulse(gamepad: u64, kind: HapticKind) -> Option<GamepadRumble> {
    let (strong, weak, millis) = match kind {
        HapticKind::None => return None,
        HapticKind::Light => (0.0, 0.25, 60),
        HapticKind::Medium => (0.25, 0.45, 80),
        HapticKind::Heavy => (0.55, 0.75, 120),
    };
    Some(GamepadRumble::Pulse {
        gamepad: Some(gamepad),
        strong,
        weak,
        duration: Duration::from_millis(millis),
    })
}

#[cfg(test)]
mod tests;

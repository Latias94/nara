use std::{collections::BTreeSet, time::Duration};

use fret_core::{
    ActiveInputDevice, InputEvent, NavDirection, PointerButton, PointerId, SeatId,
    input::{CursorIcon as FretCursor, HapticKind, KeyCode as FretKey, KeyStroke, Modifiers},
};
use nara_core::Vec2;
use nara_input::{
    ButtonTransitionPhase::{self, Pressed, Released},
    GamepadButton, GamepadRumble, InputSeatId, KeyCode, MouseButton, MouseWheelUnit,
};
use nara_window::{CursorIcon, WindowCursorHint};

use super::RouteState;

const LOGICAL_PIXELS_PER_WHEEL_LINE: f32 = 36.0;

impl RouteState {
    pub(super) fn key_event(
        &mut self,
        key: KeyCode,
        phase: ButtonTransitionPhase,
        reported_alt_graph: bool,
        consumed: bool,
        current: bool,
    ) -> Option<InputEvent> {
        let modifier = self
            .modifiers
            .update(key, phase, reported_alt_graph, consumed);
        if consumed || !current {
            return None;
        }
        let stroke = KeyStroke::logical(
            if modifier {
                FretKey::Modifier
            } else {
                fret_key(key)?
            },
            self.modifiers.current(),
        );
        Some(match phase {
            Pressed => InputEvent::KeyDown {
                stroke,
                repeat: false,
            },
            Released => InputEvent::KeyUp { stroke },
        })
    }

    pub(super) fn text_event(&self, text: &str) -> Option<InputEvent> {
        let modifiers = self.modifiers.current();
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
}

pub(super) fn pointer_button(
    id: PointerId,
    button: PointerButton,
    phase: ButtonTransitionPhase,
    position: Vec2,
) -> InputEvent {
    let point = position.to_array();
    match phase {
        Pressed => InputEvent::PointerDown { id, point, button },
        Released => InputEvent::PointerUp { id, point, button },
    }
}

pub(crate) fn wheel_delta(delta: Vec2, unit: MouseWheelUnit) -> [f32; 2] {
    let factor = match unit {
        MouseWheelUnit::Lines => LOGICAL_PIXELS_PER_WHEEL_LINE,
        MouseWheelUnit::Pixels => 1.0,
    };
    (-delta * factor).to_array()
}

pub(crate) fn mouse_button(button: MouseButton) -> PointerButton {
    match button {
        MouseButton::Left => PointerButton::Primary,
        MouseButton::Right => PointerButton::Secondary,
        MouseButton::Middle => PointerButton::Middle,
        MouseButton::Other(id) => PointerButton::Other(id),
    }
}

#[derive(Default)]
pub(crate) struct ModifierState {
    held: [bool; 8],
    locks_held: [bool; 2],
    locks_enabled: [bool; 2],
    alt_graph_keys: BTreeSet<KeyCode>,
}

impl ModifierState {
    pub(crate) fn update(
        &mut self,
        key: KeyCode,
        phase: ButtonTransitionPhase,
        reported_alt_graph: bool,
        consumed: bool,
    ) -> bool {
        if let Some(index) = match key {
            KeyCode::CapsLock => Some(0),
            KeyCode::NumLock => Some(1),
            _ => None,
        } {
            let pressed = phase == Pressed;
            if !std::mem::replace(&mut self.locks_held[index], pressed) && pressed {
                self.locks_enabled[index] = !self.locks_enabled[index];
            }
            return true;
        }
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
            self.held[index] = phase == Pressed && !consumed && !alt_graph;
        }
        alt_graph || modifier.is_some()
    }

    pub(crate) fn current(&self) -> Modifiers {
        let [
            shift_left,
            shift_right,
            ctrl_left,
            ctrl_right,
            alt_left,
            alt_right,
            meta_left,
            meta_right,
        ] = self.held;
        Modifiers {
            shift: shift_left || shift_right,
            ctrl: ctrl_left || ctrl_right,
            alt: alt_left || alt_right,
            meta: meta_left || meta_right,
            caps_lock: self.locks_enabled[0],
            num_lock: self.locks_enabled[1],
        }
    }

    pub(super) fn clear_held(&mut self) {
        *self = Self {
            locks_enabled: self.locks_enabled,
            ..Self::default()
        };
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

pub(super) fn fret_key(key: KeyCode) -> Option<FretKey> {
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

pub(super) fn gamepad_event(button: GamepadButton, seat: SeatId) -> Option<InputEvent> {
    let device = ActiveInputDevice::Gamepad;
    Some(match button {
        GamepadButton::South => InputEvent::Confirm { device, seat },
        GamepadButton::East => InputEvent::Cancel { device, seat },
        GamepadButton::LeftShoulder | GamepadButton::RightShoulder => InputEvent::KeyDown {
            stroke: KeyStroke::logical(
                FretKey::Tab,
                Modifiers {
                    shift: button == GamepadButton::LeftShoulder,
                    ..Modifiers::default()
                },
            ),
            repeat: false,
        },
        _ => navigate(dpad_direction(button)?, InputSeatId::new(seat.0)),
    })
}

pub(super) fn dpad_direction(button: GamepadButton) -> Option<NavDirection> {
    Some(match button {
        GamepadButton::DPadUp => NavDirection::Up,
        GamepadButton::DPadDown => NavDirection::Down,
        GamepadButton::DPadLeft => NavDirection::Left,
        GamepadButton::DPadRight => NavDirection::Right,
        _ => return None,
    })
}

pub(super) fn navigate(direction: NavDirection, seat: InputSeatId) -> InputEvent {
    InputEvent::Navigate {
        direction,
        device: ActiveInputDevice::Gamepad,
        seat: SeatId(seat.get()),
    }
}

pub(crate) fn cursor_hint(icon: FretCursor) -> WindowCursorHint {
    use WindowCursorHint::{Fallback, Hide, Inherit, Override};
    match icon {
        FretCursor::Default => Inherit,
        FretCursor::None => Hide,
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
        FretCursor::NwResize => Override(CursorIcon::NwResize),
        FretCursor::NeResize => Override(CursorIcon::NeResize),
        FretCursor::SwResize => Override(CursorIcon::SwResize),
        FretCursor::SeResize => Override(CursorIcon::SeResize),
        FretCursor::NResize => Override(CursorIcon::NResize),
        FretCursor::SResize => Override(CursorIcon::SResize),
        FretCursor::EResize => Override(CursorIcon::EResize),
        FretCursor::WResize => Override(CursorIcon::WResize),
        FretCursor::Cell => Override(CursorIcon::Cell),
        FretCursor::Alias => Override(CursorIcon::Alias),
        FretCursor::NoDrop => Override(CursorIcon::NoDrop),
        FretCursor::ContextMenu => Override(CursorIcon::ContextMenu),
        FretCursor::AllScroll => Override(CursorIcon::AllScroll),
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
        HapticKind::Selection => (0.0, 0.12, 20),
        HapticKind::Success => (0.15, 0.45, 75),
        HapticKind::Warning => (0.4, 0.2, 95),
        HapticKind::Error => (0.65, 0.35, 120),
    };
    Some(GamepadRumble::Pulse {
        gamepad: Some(gamepad),
        strong,
        weak,
        duration: Duration::from_millis(millis),
    })
}

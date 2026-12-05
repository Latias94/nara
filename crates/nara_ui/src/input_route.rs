use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use fret_core::{
    ActiveInputDevice, InputEvent, InputResponse, NavDirection, PointerButton, PointerId, SeatId,
    Utf16Range,
    input::{CursorIcon as FretCursor, HapticKind, KeyCode as FretKey, KeyStroke, Modifiers},
};
use nara_core::Vec2;
use nara_ecs::Resource;
use nara_input::{
    ButtonTransitionPhase::{self, Pressed, Released},
    GamepadAxis, GamepadButton, GamepadInputKind, GamepadRumble, ImeEventKind, InputEdge,
    InputEdgeKind, InputPointerId, InputSeatId, InputWindowEvent, KeyCode, KeyboardContext,
    MouseButton, MouseWheelUnit, TouchPhase,
};
use nara_window::{CursorIcon, WindowCursorHint, WindowId};

use crate::{UiDocument, UiId};

const LOGICAL_PIXELS_PER_WHEEL_LINE: f32 = 36.0;

/// Real-time repeat cadence for held directional controls and Backspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub struct UiNavigationRepeatSettings {
    pub initial_delay: Duration,
    /// A zero interval disables generated repeats.
    pub repeat_interval: Duration,
}

impl Default for UiNavigationRepeatSettings {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(400),
            repeat_interval: Duration::from_millis(80),
        }
    }
}

/// Translates ordered native edges for the seat of a presented Fret surface.
#[derive(Default, Resource)]
pub(crate) struct RouteState {
    presentation: Option<(WindowId, u64)>,
    seat: InputSeatId,
    focused: bool,
    stale_presentation: Option<(WindowId, u64)>,
    geometry_valid: bool,
    mouse: Option<Vec2>,
    touches: BTreeMap<u64, Vec2>,
    modifiers: ModifierState,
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
        self.presentation.get_or_insert((window, 0));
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
                    self.modifiers = ModifierState::default();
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
            Gamepad {
                kind:
                    GamepadInputKind::Button {
                        button,
                        phase: Pressed,
                    },
                ..
            } => gamepad_event(*button, SeatId(self.seat.get())),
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

    fn text_event(&self, text: &str) -> Option<InputEvent> {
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

#[derive(Default)]
pub(crate) struct NavigationRoute {
    translation: RouteState,
    held: BTreeMap<RepeatControl, HeldControl>,
    sticks: BTreeMap<u64, Stick>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RepeatControl {
    Key(KeyCode),
    Button(u64, GamepadButton),
    Stick(u64),
}

struct HeldControl {
    owner: UiId,
    due: Duration,
}

#[derive(Default)]
struct Stick {
    axes: Vec2,
    direction: Option<NavDirection>,
}

impl Stick {
    fn update(&mut self, axis: GamepadAxis, value: f32) -> bool {
        const ENGAGE: f32 = 0.55;
        const RELEASE: f32 = 0.40;
        const SWITCH_MARGIN: f32 = 0.15;
        match axis {
            GamepadAxis::LeftStickX => self.axes.x = value,
            GamepadAxis::LeftStickY => self.axes.y = value,
            _ => return false,
        }
        let x = self.axes.x.abs();
        let y = self.axes.y.abs();
        let threshold = if self.direction.is_some() {
            RELEASE
        } else {
            ENGAGE
        };
        let direction = if self.axes.length_squared() < threshold * threshold {
            None
        } else {
            let horizontal = match self.direction {
                Some(NavDirection::Left | NavDirection::Right) => x + SWITCH_MARGIN >= y && x > 0.0,
                Some(NavDirection::Up | NavDirection::Down) => x > y + SWITCH_MARGIN || y == 0.0,
                None => x >= y,
            };
            Some(if horizontal {
                if self.axes.x > 0.0 {
                    NavDirection::Right
                } else {
                    NavDirection::Left
                }
            } else if self.axes.y > 0.0 {
                NavDirection::Up
            } else {
                NavDirection::Down
            })
        };
        std::mem::replace(&mut self.direction, direction) != direction
    }
}

impl NavigationRoute {
    pub(crate) fn new(window: WindowId, seat: InputSeatId) -> Self {
        let mut route = Self::default();
        route.translation.reset(seat, true);
        route.translation.begin_batch((window, 0));
        route
    }

    pub(crate) fn begin_batch(&mut self) {
        self.translation.last_key_accepts_text = None;
    }

    pub(crate) fn modifiers(&self) -> Modifiers {
        self.translation.modifiers.current()
    }

    pub(crate) fn route_edge(
        &mut self,
        edge: &InputEdge,
        consumed: bool,
        now: Duration,
        settings: UiNavigationRepeatSettings,
        mut dispatch: impl FnMut(InputEvent, Option<u64>) -> (InputResponse, Option<UiId>),
    ) -> bool {
        let transition = match edge.kind {
            InputEdgeKind::Key { key, phase } if repeatable_key(key) => {
                Some((RepeatControl::Key(key), phase))
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Button { button, phase },
            } if dpad_direction(button).is_some() => {
                Some((RepeatControl::Button(gamepad, button), phase))
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Axis { axis, value },
            } if matches!(axis, GamepadAxis::LeftStickX | GamepadAxis::LeftStickY) => {
                self.translation.last_key_accepts_text = None;
                let control = RepeatControl::Stick(gamepad);
                let stick = self.sticks.entry(gamepad).or_default();
                let changed = stick.update(axis, value.get());
                if consumed || stick.direction.is_none() {
                    self.held.remove(&control);
                    return false;
                }
                if !changed {
                    return self.held.contains_key(&control);
                }
                self.held.remove(&control);
                let direction = stick.direction.unwrap_or(NavDirection::Up);
                let (response, owner) = dispatch(navigate(direction, edge.seat), Some(gamepad));
                self.start_repeat(control, owner, now, settings);
                return response.consumed;
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Disconnected,
            } => {
                self.sticks.remove(&gamepad);
                self.held
                    .retain(|control, _| control.gamepad() != Some(gamepad));
                None
            }
            _ => None,
        };
        if let Some((control, phase)) = transition {
            if phase == Released || consumed {
                self.held.remove(&control);
            } else if self.held.contains_key(&control) {
                self.translation.last_key_accepts_text = None;
                return true;
            }
        }
        let mut owner = None;
        let claimed = self
            .translation
            .route_edge(edge, consumed, None, |event, gamepad| {
                let (response, target) = dispatch(event, gamepad);
                owner = target;
                (response, FretCursor::Default)
            });
        if let Some((control, Pressed)) = transition {
            self.start_repeat(control, owner, now, settings);
        }
        claimed
    }

    pub(crate) fn repeat(
        &mut self,
        now: Duration,
        settings: UiNavigationRepeatSettings,
        mut dispatch: impl FnMut(UiId, Option<(InputEvent, Option<u64>)>) -> bool,
    ) {
        let modifiers = self.translation.modifiers.current();
        let seat = self.translation.seat;
        self.held.retain(|control, held| {
            let event = (!settings.repeat_interval.is_zero() && now >= held.due)
                .then(|| match *control {
                    RepeatControl::Key(key) => fret_key(key).map(|key| InputEvent::KeyDown {
                        stroke: KeyStroke::logical(key, modifiers),
                        repeat: true,
                    }),
                    RepeatControl::Button(_, button) => {
                        dpad_direction(button).map(|direction| navigate(direction, seat))
                    }
                    RepeatControl::Stick(gamepad) => self
                        .sticks
                        .get(&gamepad)?
                        .direction
                        .map(|direction| navigate(direction, seat)),
                })
                .flatten()
                .map(|event| (event, control.gamepad()));
            if event.is_some() {
                // Emit at most once per frame and keep the cadence through variable frame times.
                let late = (now - held.due).as_nanos() % settings.repeat_interval.as_nanos();
                let late =
                    Duration::new((late / 1_000_000_000) as u64, (late % 1_000_000_000) as u32);
                held.due = now.saturating_add(settings.repeat_interval - late);
            }
            dispatch(held.owner, event)
        });
    }

    fn start_repeat(
        &mut self,
        control: RepeatControl,
        owner: Option<UiId>,
        now: Duration,
        settings: UiNavigationRepeatSettings,
    ) {
        if let Some(owner) = owner {
            self.held.insert(
                control,
                HeldControl {
                    owner,
                    due: now.saturating_add(settings.initial_delay),
                },
            );
        }
    }
}

impl RepeatControl {
    fn gamepad(self) -> Option<u64> {
        match self {
            Self::Key(_) => None,
            Self::Button(pad, _) | Self::Stick(pad) => Some(pad),
        }
    }
}

fn repeatable_key(key: KeyCode) -> bool {
    use KeyCode::*;
    matches!(
        key,
        ArrowUp | ArrowDown | ArrowLeft | ArrowRight | Backspace | NumpadBackspace
    )
}

fn pointer_button(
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
        }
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

fn gamepad_event(button: GamepadButton, seat: SeatId) -> Option<InputEvent> {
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

fn dpad_direction(button: GamepadButton) -> Option<NavDirection> {
    Some(match button {
        GamepadButton::DPadUp => NavDirection::Up,
        GamepadButton::DPadDown => NavDirection::Down,
        GamepadButton::DPadLeft => NavDirection::Left,
        GamepadButton::DPadRight => NavDirection::Right,
        _ => return None,
    })
}

fn navigate(direction: NavDirection, seat: InputSeatId) -> InputEvent {
    InputEvent::Navigate {
        direction,
        device: ActiveInputDevice::Gamepad,
        seat: SeatId(seat.get()),
    }
}

pub(crate) fn cursor_hint(icon: FretCursor) -> WindowCursorHint {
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

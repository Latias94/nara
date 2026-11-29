use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use fret_core::{
    ActiveInputDevice, ChangeSource, InputEvent, InputResponse, NavDirection, PointerButton,
    PointerId, UiAction,
    input::{
        CursorIcon as FretCursor, HapticKind, KeyCode as FretKey, KeyStroke, Modifiers, UiCue,
    },
};
use nara::{
    app::{App, CoreStage::First, FrameIntent, PluginError},
    audio::{AudioBusId, AudioClip, AudioMixer},
    core::Vec2,
    ecs::{
        DetectChangesMut, IntoScheduleConfigs, NonSend, Query, Res, ResMut, Resource, SystemParam,
        bevy_ecs::message::{Message, MessageWriter},
    },
    input::{
        ButtonTransitionPhase::{self, Pressed, Released},
        GamepadButton, GamepadInputKind, GamepadRumble, ImeEventKind, InputEdge, InputEdgeKind,
        InputFrame, InputPointerId, InputSeatId, InputSet, InputWindowEvent, KeyCode,
        KeyboardContext, MouseButton, MouseWheelUnit, TouchPhase,
    },
    window::{CursorIcon, Window, WindowCursorHint, WindowId},
};

use crate::{PresentedFrame, SharedUi, hud::Hud};

const CLICK_CUE: &str = "audio/click.wav";
const LOGICAL_PIXELS_PER_WHEEL_LINE: f32 = 36.0;

/// A Fret action and the authored name of a trigger, when one is available.
#[derive(Debug)]
pub(crate) struct FretUiAction {
    pub(crate) action: UiAction,
    pub(crate) name: Option<String>,
}

impl Message for FretUiAction {}

/// The authored cue and whether the mixer accepted its sound on the SFX bus.
#[derive(Debug)]
pub(crate) struct FretUiCue {
    pub(crate) cue: UiCue,
    pub(crate) audio_started: bool,
}

impl Message for FretUiCue {}

/// The seat that owns this HUD's focus and pointer state.
#[derive(Default, Resource)]
pub(crate) struct FretUiInputSeat(pub(crate) InputSeatId);

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    let clip = AudioClip::from_bytes(quiet_click_wav()).map_err(crate::setup_error)?;
    app.init_resource::<RouteState>()?
        .init_resource::<FretUiInputSeat>()?
        .insert_resource(ClickClip(clip))?
        .add_message::<FretUiAction>()?
        .add_message::<FretUiCue>()?
        .add_systems(First, route_input.in_set(InputSet::RouteUi))?
        .add_systems(FrameIntent, route_input.in_set(InputSet::RouteUi))?;
    Ok(())
}

#[derive(Resource)]
struct ClickClip(AudioClip);

#[derive(SystemParam)]
struct UiOutput<'w> {
    actions: MessageWriter<'w, FretUiAction>,
    cues: MessageWriter<'w, FretUiCue>,
    rumble: MessageWriter<'w, GamepadRumble>,
    click: Res<'w, ClickClip>,
    mixer: Option<ResMut<'w, AudioMixer>>,
}

impl UiOutput<'_> {
    fn dispatch(
        &mut self,
        hud: &mut Hud,
        event: InputEvent,
        gamepad: Option<u64>,
    ) -> InputResponse {
        let response = hud.dispatch(event);
        self.drain(hud, gamepad);
        response
    }

    fn drain(&mut self, hud: &mut Hud, gamepad: Option<u64>) {
        for (action, name) in hud.drain_actions() {
            self.actions.write(FretUiAction { action, name });
        }
        for cue in hud.drain_cues() {
            let audio_started = cue.cue.0.as_str() == CLICK_CUE
                && self.mixer.as_mut().is_some_and(|mixer| {
                    mixer.play_one_shot(&self.click.0, &AudioBusId::SFX).is_ok()
                });
            if cue.source_kind == ChangeSource::Gamepad
                && let Some(pulse) = gamepad.and_then(|id| haptic_pulse(id, cue.haptic))
            {
                self.rumble.write(pulse);
            }
            self.cues.write(FretUiCue { cue, audio_started });
        }
    }
}

#[derive(Default, Resource)]
struct RouteState {
    window: Option<WindowId>,
    seat: InputSeatId,
    focused: bool,
    stale_frame: Option<u64>,
    mouse: Option<Vec2>,
    touches: BTreeMap<u64, Vec2>,
    modifiers: [bool; 8],
    alt_graph_keys: BTreeSet<KeyCode>,
    last_key_accepts_text: Option<(KeyCode, bool)>,
    cursor: Option<WindowCursorHint>,
}

fn route_input(
    shared: NonSend<SharedUi>,
    mut state: ResMut<RouteState>,
    seat: Res<FretUiInputSeat>,
    mut input: ResMut<InputFrame>,
    mut windows: Query<(&Window, &mut WindowCursorHint)>,
    mut output: UiOutput,
) {
    if input.is_resolved() {
        return;
    }
    let mut ui = shared.borrow_mut();
    let presented = ui.presented;
    output.drain(&mut ui.hud, None);

    let window = presented.map(|frame| frame.window);
    if (state.window, state.seat) != (window, seat.0) {
        if let Some(previous) = state.window {
            output.dispatch(&mut ui.hud, InputEvent::WindowFocus(false), None);
            set_cursor(&mut windows, previous, WindowCursorHint::Inherit);
        }
        let focused = windows
            .iter()
            .any(|(candidate, _)| Some(candidate.id) == window && candidate.focused);
        *state = RouteState {
            window,
            seat: seat.0,
            focused,
            ..Default::default()
        };
        if focused {
            output.dispatch(&mut ui.hud, InputEvent::WindowFocus(true), None);
        }
    }
    let Some(presented) = presented else { return };
    state.stale_frame = state
        .stale_frame
        .filter(|index| *index == presented.frame_index);
    // Winit submits a key press and its optional text in the same input batch.
    state.last_key_accepts_text = None;
    for index in 0..input.edges().len() {
        let edge = &input.edges()[index];
        let mouse_capture = match edge.kind {
            InputEdgeKind::PointerButton {
                phase: Released, ..
            } => ui.hud.mouse_capture_button(),
            _ => None,
        };
        if state.route_edge(
            presented,
            edge,
            input.is_consumed(index),
            mouse_capture,
            |event, gamepad| output.dispatch(&mut ui.hud, event, gamepad),
        ) {
            input.consume(index);
        }
    }
    // A presentation hook can clear the window hint between input batches.
    if let Some(hint) = state.cursor.take() {
        set_cursor(&mut windows, presented.window, hint);
    }
}

fn set_cursor(
    windows: &mut Query<(&Window, &mut WindowCursorHint)>,
    id: WindowId,
    value: WindowCursorHint,
) {
    if let Some((_, mut hint)) = windows.iter_mut().find(|(window, _)| window.id == id) {
        hint.set_if_neq(value);
    }
}

impl RouteState {
    fn route_edge(
        &mut self,
        presented: PresentedFrame,
        edge: &InputEdge,
        consumed: bool,
        mouse_capture: Option<PointerButton>,
        mut dispatch: impl FnMut(InputEvent, Option<u64>) -> InputResponse,
    ) -> bool {
        if edge.window.get() != presented.window.get() {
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
                        self.stale_frame = Some(presented.frame_index);
                    }
                    self.focused = false;
                    self.clear_mouse();
                    self.touches.clear();
                    self.modifiers = [false; 8];
                    self.alt_graph_keys.clear();
                    dispatch(InputEvent::WindowFocus(false), None);
                }
                InputWindowEvent::Resized { .. } | InputWindowEvent::ScaleFactorChanged { .. } => {
                    self.stale_frame = Some(presented.frame_index);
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
        let current = self.stale_frame != Some(presented.frame_index);
        let Some(event) = self.translate(edge, consumed, current, mouse_capture) else {
            if consumed {
                self.last_key_accepts_text = pressed_key.map(|key| (key, false));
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
            self.cursor = Some(cursor_hint(response.cursor));
        }
        response.consumed
    }

    fn clear_mouse(&mut self) {
        self.mouse = None;
        self.cursor = Some(WindowCursorHint::Inherit);
    }

    fn translate(
        &mut self,
        edge: &InputEdge,
        consumed: bool,
        current: bool,
        mouse_capture: Option<PointerButton>,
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
                // Fret cancels the entire pointer, so leave unrelated captures and drags alone.
                if mouse_capture.is_some_and(|captured| captured != mouse_button(*button)) {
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

fn haptic_pulse(gamepad: u64, kind: HapticKind) -> Option<GamepadRumble> {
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

fn quiet_click_wav() -> Vec<u8> {
    const RATE: u32 = 24_000;
    const SAMPLES: u32 = 720;
    const DATA_BYTES: u32 = SAMPLES * 2;
    let mut wav = Vec::with_capacity(44 + DATA_BYTES as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + DATA_BYTES).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00");
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes());
    wav.extend_from_slice(b"\x02\x00\x10\x00data");
    wav.extend_from_slice(&DATA_BYTES.to_le_bytes());
    for index in 0..SAMPLES {
        let time = index as f32 / RATE as f32;
        let envelope = (time / 0.002).min(1.0) * (1.0 - index as f32 / SAMPLES as f32).powi(3);
        let sample = (std::f32::consts::TAU * 1_200.0 * time).sin() * envelope * 0.08;
        wav.extend_from_slice(&((sample * f32::from(i16::MAX)) as i16).to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests;

use nara_core::{Vec2, Vec3};
use nara_input::{
    ButtonTransitionPhase, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputWindowEvent, InputWindowId, KeyCode, MouseButton, MouseWheelUnit, TouchPhase,
};

const LEFT: u8 = 1 << 0;
const RIGHT: u8 = 1 << 1;
const DOWN: u8 = 1 << 2;
const UP: u8 = 1 << 3;
const BACK: u8 = 1 << 4;
const FORWARD: u8 = 1 << 5;
const LEFT_SHIFT: u8 = 1 << 6;
const RIGHT_SHIFT: u8 = 1 << 7;

const WHEEL_PIXELS_PER_LINE: f32 = 40.0;

#[derive(Debug, Default)]
pub(super) struct RoutedInput {
    endpoint: Option<(InputWindowId, InputSeatId)>,
    held: u8,
    look: bool,
    pan: bool,
    position: Option<Vec2>,
}

#[derive(Default)]
pub(super) struct RigControls {
    pub(super) movement: Vec3,
    pub(super) boost: bool,
    pub(super) look: Vec2,
    pub(super) pan: Vec2,
    pub(super) wheel: f32,
}

impl RoutedInput {
    pub(super) fn sample(
        &mut self,
        frame: &InputFrame,
        window: Option<InputWindowId>,
        seat: Option<InputSeatId>,
    ) -> RigControls {
        let endpoint = window.zip(seat);
        if endpoint != self.endpoint {
            *self = Self {
                endpoint,
                ..Self::default()
            };
        }
        let mut controls = RigControls::default();
        let Some((window, seat)) = endpoint else {
            return controls;
        };
        for (index, edge) in frame.edges().iter().enumerate() {
            if edge.window != window {
                continue;
            }
            let consumed = frame.is_consumed(index);
            match edge.kind {
                InputEdgeKind::Window(
                    InputWindowEvent::Focused(false)
                    | InputWindowEvent::CloseRequested
                    | InputWindowEvent::SurfaceRetired,
                ) => {
                    self.held = 0;
                    self.cancel_pointer(&mut controls);
                }
                InputEdgeKind::Window(
                    InputWindowEvent::Resized { .. } | InputWindowEvent::ScaleFactorChanged { .. },
                ) => self.cancel_pointer(&mut controls),
                _ if edge.seat != seat => {}
                InputEdgeKind::Key { key, phase } => {
                    let mask = match key {
                        KeyCode::KeyA => LEFT,
                        KeyCode::KeyD => RIGHT,
                        KeyCode::KeyQ => DOWN,
                        KeyCode::KeyE => UP,
                        KeyCode::KeyS => BACK,
                        KeyCode::KeyW => FORWARD,
                        KeyCode::ShiftLeft => LEFT_SHIFT,
                        KeyCode::ShiftRight => RIGHT_SHIFT,
                        _ => continue,
                    };
                    match phase {
                        ButtonTransitionPhase::Pressed if !consumed => self.held |= mask,
                        ButtonTransitionPhase::Released => self.held &= !mask,
                        _ => {}
                    }
                }
                InputEdgeKind::PointerButton {
                    pointer: InputPointerId::PRIMARY,
                    button,
                    phase,
                    position,
                } => {
                    let active = match button {
                        MouseButton::Right => &mut self.look,
                        MouseButton::Middle => &mut self.pan,
                        _ => continue,
                    };
                    if let Some(position) = position {
                        self.position = Some(position);
                    }
                    match phase {
                        ButtonTransitionPhase::Pressed if !consumed => *active = true,
                        ButtonTransitionPhase::Released => *active = false,
                        _ => {}
                    }
                }
                InputEdgeKind::PointerMoved {
                    pointer: InputPointerId::PRIMARY,
                    position,
                } => {
                    if let Some(previous) = self.position.replace(position)
                        && !consumed
                    {
                        let delta = position - previous;
                        if self.look {
                            controls.look += delta;
                        }
                        if self.pan {
                            controls.pan += delta;
                        }
                    }
                }
                InputEdgeKind::PointerLeft {
                    pointer: InputPointerId::PRIMARY,
                } => {
                    self.cancel_pointer(&mut controls);
                }
                InputEdgeKind::Wheel {
                    pointer: InputPointerId::PRIMARY,
                    delta,
                    unit,
                    phase,
                    position: Some(_),
                } if !consumed && phase != TouchPhase::Cancelled => {
                    controls.wheel += match unit {
                        MouseWheelUnit::Lines => delta.y,
                        MouseWheelUnit::Pixels => delta.y / WHEEL_PIXELS_PER_LINE,
                    };
                }
                _ => {}
            }
        }
        let held = |mask| if self.held & mask != 0 { 1.0 } else { 0.0 };
        controls.movement = Vec3::new(
            held(RIGHT) - held(LEFT),
            held(UP) - held(DOWN),
            held(FORWARD) - held(BACK),
        );
        controls.boost = self.held & (LEFT_SHIFT | RIGHT_SHIFT) != 0;
        controls
    }

    fn cancel_pointer(&mut self, controls: &mut RigControls) {
        self.look = false;
        self.pan = false;
        self.position = None;
        controls.look = Vec2::ZERO;
        controls.pan = Vec2::ZERO;
        controls.wheel = 0.0;
    }
}

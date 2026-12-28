use std::collections::BTreeMap;

use nara_core::Vec2;
use nara_ecs::Resource;

use crate::{
    ButtonTransitionPhase::Pressed,
    GamepadAxis, GamepadInputKind, InputEdge, InputEdgeKind, InputPointerId, InputSeatId,
    InputWindowId,
    axis::GAMEPAD_NEUTRAL,
    control::{ControlLoss, Device},
};

const POINTER_ACTIVITY_DISTANCE: f32 = 4.0;
const AXIS_ACTIVITY_MAGNITUDE: f32 = 0.3;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum InputDeviceKind {
    #[default]
    KeyboardMouse,
    Gamepad(u64),
}

/// Last active input device for each seat. Pointer jitter and gamepad drift leave it unchanged.
#[derive(Debug, Default, Resource)]
pub struct ActiveInputDevice {
    seats: BTreeMap<InputSeatId, (InputWindowId, InputDeviceKind)>,
    pointer_motion: BTreeMap<(InputWindowId, InputSeatId, InputPointerId), PointerMotion>,
    axis_anchors: BTreeMap<(InputWindowId, InputSeatId, u64, GamepadAxis), f32>,
}

#[derive(Debug)]
struct PointerMotion {
    anchor: Vec2,
    latest: Vec2,
}

impl PointerMotion {
    fn new(position: Vec2) -> Self {
        Self {
            anchor: position,
            latest: position,
        }
    }
}

impl ActiveInputDevice {
    #[must_use]
    pub fn primary(&self) -> InputDeviceKind {
        self.for_seat(InputSeatId::PRIMARY)
    }

    #[must_use]
    pub fn for_seat(&self, seat: InputSeatId) -> InputDeviceKind {
        self.seats
            .get(&seat)
            .map(|(_, kind)| *kind)
            .unwrap_or_default()
    }

    pub(crate) fn observe(&mut self, edge: &InputEdge) {
        let InputEdge { window, seat, .. } = *edge;
        if let Some(loss) = ControlLoss::from_edge(edge) {
            self.seats.retain(|&seat, &mut (window, device)| {
                !loss.affects_device(
                    window,
                    seat,
                    match device {
                        InputDeviceKind::KeyboardMouse => Device::Keyboard,
                        InputDeviceKind::Gamepad(id) => Device::Gamepad(id),
                    },
                )
            });
            self.pointer_motion.retain(|&(window, seat, pointer), _| {
                !loss.affects_device(window, seat, Device::Pointer(pointer))
            });
            self.axis_anchors.retain(|&(window, seat, gamepad, _), _| {
                !loss.affects_device(window, seat, Device::Gamepad(gamepad))
            });
        }
        let device = match edge.kind {
            InputEdgeKind::Key { phase: Pressed, .. } => InputDeviceKind::KeyboardMouse,
            InputEdgeKind::PointerButton {
                pointer,
                position,
                phase: Pressed,
                ..
            } => {
                if let Some(position) = position {
                    self.pointer_motion
                        .insert((window, seat, pointer), PointerMotion::new(position));
                }
                InputDeviceKind::KeyboardMouse
            }
            InputEdgeKind::PointerMoved { pointer, position } => {
                let motion = self
                    .pointer_motion
                    .entry((window, seat, pointer))
                    .or_insert_with(|| PointerMotion::new(position));
                motion.latest = position;
                if motion.anchor.distance_squared(position) < POINTER_ACTIVITY_DISTANCE.powi(2) {
                    return;
                }
                motion.anchor = position;
                InputDeviceKind::KeyboardMouse
            }
            InputEdgeKind::MouseMotion { delta, .. } => {
                if delta.length_squared() < POINTER_ACTIVITY_DISTANCE.powi(2) {
                    return;
                }
                InputDeviceKind::KeyboardMouse
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Button { phase: Pressed, .. },
            } => InputDeviceKind::Gamepad(gamepad),
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Axis { axis, value },
            } => {
                let key = (window, seat, gamepad, axis);
                let value = value.get();
                let magnitude = value.abs();
                if magnitude <= GAMEPAD_NEUTRAL {
                    self.axis_anchors.remove(&key);
                    return;
                }
                let anchor = self.axis_anchors.entry(key).or_default();
                if value * *anchor < 0.0 {
                    *anchor = 0.0;
                }
                if magnitude < anchor.abs() {
                    *anchor = value;
                    return;
                }
                if magnitude < AXIS_ACTIVITY_MAGNITUDE || magnitude - anchor.abs() < GAMEPAD_NEUTRAL
                {
                    return;
                }
                *anchor = value;
                InputDeviceKind::Gamepad(gamepad)
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Disconnected,
            } => {
                if self.seats.get(&seat) == Some(&(window, InputDeviceKind::Gamepad(gamepad))) {
                    self.seats.remove(&seat);
                }
                return;
            }
            _ => return,
        };
        if matches!(device, InputDeviceKind::Gamepad(_))
            && self.for_seat(seat) == InputDeviceKind::KeyboardMouse
        {
            for (&(_, player, _), motion) in &mut self.pointer_motion {
                if player == seat {
                    motion.anchor = motion.latest;
                }
            }
        }
        self.seats.insert(seat, (window, device));
    }
}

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
    pointer_anchors: BTreeMap<(InputWindowId, InputSeatId, InputPointerId), Vec2>,
    axis_anchors: BTreeMap<(InputWindowId, InputSeatId, u64, GamepadAxis), f32>,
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
            self.pointer_anchors.retain(|&(window, seat, pointer), _| {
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
                    self.pointer_anchors
                        .insert((window, seat, pointer), position);
                }
                InputDeviceKind::KeyboardMouse
            }
            InputEdgeKind::PointerMoved { pointer, position } => {
                let anchor = self
                    .pointer_anchors
                    .entry((window, seat, pointer))
                    .or_insert(position);
                if anchor.distance_squared(position) < POINTER_ACTIVITY_DISTANCE.powi(2) {
                    return;
                }
                *anchor = position;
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
                if value.abs() <= GAMEPAD_NEUTRAL {
                    self.axis_anchors.remove(&key);
                    return;
                }
                if self
                    .axis_anchors
                    .get(&key)
                    .is_some_and(|last| (value - last).abs() < GAMEPAD_NEUTRAL)
                {
                    return;
                }
                self.axis_anchors.insert(key, value);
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
        self.seats.insert(seat, (window, device));
    }
}

use std::{error::Error, fmt, sync::Arc};

use crate::{GamepadLayout, InputSeatId, InputWindowId};
use nara_ecs::Resource;

use super::DeviceId;

/// The window and seat that receive a controller's input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GamepadRoute {
    pub window: InputWindowId,
    pub seat: InputSeatId,
}

impl GamepadRoute {
    #[must_use]
    pub const fn new(window: InputWindowId, seat: InputSeatId) -> Self {
        Self { window, seat }
    }
}

/// Identifies one current connection in its original inventory.
///
/// Tokens have no constructor, serialization or persistent hardware identity. A reconnect,
/// including one with the same native label, produces a different token.
#[derive(Debug, Clone)]
pub struct GamepadDeviceToken {
    pub(super) owner: Arc<()>,
    pub(super) serial: u64,
}

impl PartialEq for GamepadDeviceToken {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner) && self.serial == other.serial
    }
}

impl Eq for GamepadDeviceToken {}

/// Read-only metadata for a currently connected gamepad.
#[derive(Debug)]
pub struct GamepadDevice {
    pub(super) token: GamepadDeviceToken,
    pub(super) name: String,
    pub(super) layout: GamepadLayout,
    pub(super) route: Option<GamepadRoute>,
    pub(super) emitted_route: Option<GamepadRoute>,
    pub(super) pending_stop: super::rumble::PendingStop,
    pub(super) native: DeviceId,
    // State at the delivery cursor, independent of samples not yet dispatched.
    pub(super) active: Vec<crate::GamepadInputKind>,
    pub(super) supports_rumble: bool,
    pub(super) hardware_deadzones: [f32; 4],
}

impl GamepadDevice {
    pub(super) fn observe(&mut self, kind: crate::GamepadInputKind) {
        use crate::{AxisValue, ButtonTransitionPhase, GamepadInputKind as Kind};
        let active = match kind {
            Kind::Button { button, phase } => {
                self.active
                    .retain(|k| !matches!(k,Kind::Button{button:b,..} if *b==button));
                phase == ButtonTransitionPhase::Pressed
            }
            Kind::Axis { axis, value } => {
                self.active
                    .retain(|k| !matches!(k,Kind::Axis{axis:a,..} if *a==axis));
                value != AxisValue::ZERO
            }
            _ => false,
        };
        if active {
            self.active.push(kind);
        }
    }

    #[must_use]
    pub const fn id(&self) -> u64 {
        self.token.serial
    }

    #[must_use]
    pub fn token(&self) -> GamepadDeviceToken {
        self.token.clone()
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn layout(&self) -> GamepadLayout {
        self.layout
    }

    #[must_use]
    pub const fn route(&self) -> Option<GamepadRoute> {
        self.route
    }

    /// Whether the active provider can play rumble on this connection.
    #[must_use]
    pub const fn supports_rumble(&self) -> bool {
        self.supports_rumble
    }
}

/// A refused assignment leaves the original device route unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamepadAssignmentError {
    ForeignToken,
    StaleToken,
    Closed,
}

impl fmt::Display for GamepadAssignmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "gamepad assignment refused: {self:?}")
    }
}

impl Error for GamepadAssignmentError {}

/// Bounded connected-device inventory and explicit per-device assignment owner.
///
/// Changes take effect at the start of the next input poll. Unassignment stays in effect
/// for that connection until explicitly changed.
#[derive(Debug, Resource)]
pub struct GamepadDevices {
    pub(super) owner: Arc<()>,
    pub(super) devices: Vec<GamepadDevice>,
    pub(super) state: InventoryState,
    pub(super) capacity_warned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InventoryState {
    Pending,
    Unavailable,
    Active,
    Closed,
}

impl GamepadDevices {
    /// Whether the platform backend started successfully, even if no controller is connected yet.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.state == InventoryState::Active
    }

    #[must_use]
    pub fn connected(&self) -> &[GamepadDevice] {
        &self.devices
    }

    /// Returns the OS/hardware deadzone reported for a stick axis on a connected native gamepad.
    #[must_use]
    pub(crate) fn hardware_deadzone(&self, id: u64, axis: crate::GamepadAxis) -> f32 {
        let slot = match axis {
            crate::GamepadAxis::LeftStickX => 0,
            crate::GamepadAxis::LeftStickY => 1,
            crate::GamepadAxis::RightStickX => 2,
            crate::GamepadAxis::RightStickY => 3,
            _ => return 0.0,
        };
        self.devices
            .iter()
            .find(|device| device.id() == id)
            .map_or(0.0, |device| device.hardware_deadzones[slot])
    }

    pub fn assign(
        &mut self,
        token: &GamepadDeviceToken,
        route: GamepadRoute,
    ) -> Result<(), GamepadAssignmentError> {
        self.set_route(token, Some(route))
    }

    pub fn unassign(&mut self, token: &GamepadDeviceToken) -> Result<(), GamepadAssignmentError> {
        self.set_route(token, None)
    }

    fn set_route(
        &mut self,
        token: &GamepadDeviceToken,
        route: Option<GamepadRoute>,
    ) -> Result<(), GamepadAssignmentError> {
        if !Arc::ptr_eq(&self.owner, &token.owner) {
            return Err(GamepadAssignmentError::ForeignToken);
        }
        if self.state == InventoryState::Closed {
            return Err(GamepadAssignmentError::Closed);
        }
        let device = self
            .devices
            .iter_mut()
            .find(|d| d.token == *token)
            .ok_or(GamepadAssignmentError::StaleToken)?;
        device.route = route;
        Ok(())
    }
}

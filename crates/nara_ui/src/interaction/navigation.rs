use std::time::Duration;

use nara_input::{GamepadAxis, GamepadButton, KeyCode};

use super::UiActivationSource;

const STICK_ENGAGE: f32 = 0.55;
const STICK_RELEASE: f32 = 0.35;
const STICK_SWITCH_MARGIN: f32 = 0.10;
const INITIAL_REPEAT: Duration = Duration::from_millis(350);
const CONTINUOUS_REPEAT: Duration = Duration::from_millis(110);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub(super) const fn vector(self) -> [f32; 2] {
        match self {
            Self::Left => [-1.0, 0.0],
            Self::Right => [1.0, 0.0],
            Self::Up => [0.0, -1.0],
            Self::Down => [0.0, 1.0],
        }
    }

    pub(super) const fn increases(self) -> bool {
        matches!(self, Self::Right | Self::Up)
    }

    pub(super) const fn is_horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    fn strength(self, [horizontal, vertical]: [f32; 2]) -> f32 {
        let [x, y] = self.vector();
        horizontal * x + vertical * y
    }
}

pub(super) enum FocusCommand {
    Cycle { previous: bool },
    Move(Direction),
    Activate,
    Clear,
}

pub(super) fn keyboard_command(key: KeyCode, shift: bool) -> Option<FocusCommand> {
    Some(match key {
        KeyCode::Tab => FocusCommand::Cycle { previous: shift },
        KeyCode::ArrowLeft => FocusCommand::Move(Direction::Left),
        KeyCode::ArrowRight => FocusCommand::Move(Direction::Right),
        KeyCode::ArrowUp => FocusCommand::Move(Direction::Up),
        KeyCode::ArrowDown => FocusCommand::Move(Direction::Down),
        KeyCode::Enter | KeyCode::NumpadEnter | KeyCode::Space => FocusCommand::Activate,
        KeyCode::Escape => FocusCommand::Clear,
        _ => return None,
    })
}

pub(super) fn gamepad_command(button: GamepadButton) -> Option<FocusCommand> {
    Some(match button {
        GamepadButton::DPadLeft => FocusCommand::Move(Direction::Left),
        GamepadButton::DPadRight => FocusCommand::Move(Direction::Right),
        GamepadButton::DPadUp => FocusCommand::Move(Direction::Up),
        GamepadButton::DPadDown => FocusCommand::Move(Direction::Down),
        GamepadButton::South => FocusCommand::Activate,
        GamepadButton::East => FocusCommand::Clear,
        _ => return None,
    })
}

#[derive(Default)]
pub(super) struct LeftStick {
    owner: Option<u64>,
    sample: [f32; 2],
    held: Option<(Direction, Duration)>,
}

impl LeftStick {
    pub(super) fn is_navigation_axis(axis: GamepadAxis) -> bool {
        matches!(axis, GamepadAxis::LeftStickX | GamepadAxis::LeftStickY)
    }

    pub(super) fn is_active(&self, gamepad: u64) -> bool {
        self.owner == Some(gamepad) && self.held.is_some()
    }

    pub(super) fn reset_owner(&mut self, gamepad: u64) {
        if self.owner == Some(gamepad) {
            *self = Self::default();
        }
    }

    pub(super) fn sample(
        &mut self,
        gamepad: u64,
        axis: GamepadAxis,
        value: f32,
        now: Duration,
    ) -> Option<Direction> {
        let is_vertical = axis == GamepadAxis::LeftStickY;
        if self.owner != Some(gamepad) {
            if self.held.is_some() && value.abs() < STICK_ENGAGE {
                return None;
            }
            *self = Self {
                owner: Some(gamepad),
                ..Self::default()
            };
        }
        self.sample[usize::from(is_vertical)] = if is_vertical { -value } else { value };
        let [horizontal, vertical] = self.sample;
        let dominant = if horizontal.abs() >= vertical.abs() {
            if horizontal < 0.0 {
                Direction::Left
            } else {
                Direction::Right
            }
        } else if vertical < 0.0 {
            Direction::Up
        } else {
            Direction::Down
        };
        let strength = dominant.strength(self.sample);
        if let Some((previous, _)) = self.held {
            let previous_strength = previous.strength(self.sample);
            if previous_strength >= STICK_RELEASE
                && (strength < STICK_ENGAGE || strength < previous_strength + STICK_SWITCH_MARGIN)
            {
                return None;
            }
        }
        if strength < STICK_ENGAGE {
            self.held = None;
            return None;
        }
        self.held = Some((dominant, now.saturating_add(INITIAL_REPEAT)));
        Some(dominant)
    }

    pub(super) fn repeat(&mut self, now: Duration) -> Option<(FocusCommand, UiActivationSource)> {
        let (direction, deadline) = self.held?;
        if now < deadline {
            return None;
        }
        self.held = Some((direction, now.saturating_add(CONTINUOUS_REPEAT)));
        Some((FocusCommand::Move(direction), UiActivationSource::Gamepad))
    }
}

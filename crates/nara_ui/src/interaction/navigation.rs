use std::{collections::BTreeMap, time::Duration};

use nara_input::{GamepadAxis, GamepadButton, KeyCode};

const STICK_ENGAGE: f32 = 0.70;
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
    samples: BTreeMap<u64, StickSample>,
    held: Option<HeldStick>,
}

#[derive(Default)]
struct StickSample {
    axes: [f32; 2],
    needs_center: bool,
}

#[derive(Clone, Copy)]
struct HeldStick {
    gamepad: u64,
    direction: Direction,
    repeat_at: Duration,
}

impl LeftStick {
    pub(super) fn is_navigation_axis(axis: GamepadAxis) -> bool {
        matches!(axis, GamepadAxis::LeftStickX | GamepadAxis::LeftStickY)
    }

    pub(super) fn is_active(&self, gamepad: u64) -> bool {
        self.held.is_some_and(|held| held.gamepad == gamepad)
    }

    pub(super) fn disarm(&mut self) {
        self.held = None;
        for sample in self.samples.values_mut() {
            sample.needs_center = true;
        }
    }

    pub(super) fn reset_device(&mut self, gamepad: u64) {
        self.samples.remove(&gamepad);
        if self.is_active(gamepad) {
            self.held = None;
        }
    }

    pub(super) fn finish_input_batch(&mut self) {
        // Native backends can deliver a controller reading one axis at a time.
        self.samples
            .retain(|_, sample| sample.axes.iter().any(|value| value.abs() > STICK_RELEASE));
    }

    pub(super) fn sample(
        &mut self,
        gamepad: u64,
        axis: GamepadAxis,
        value: f32,
        now: Duration,
        available: bool,
    ) -> Option<Direction> {
        let was_active = self.is_active(gamepad);
        let sample = self.samples.entry(gamepad).or_default();
        let is_vertical = axis == GamepadAxis::LeftStickY;
        sample.axes[usize::from(is_vertical)] = if is_vertical { -value } else { value };
        let [horizontal, vertical] = sample.axes;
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
        let strength = dominant.strength(sample.axes);
        if strength <= STICK_RELEASE {
            sample.needs_center = false;
            if was_active {
                self.held = None;
            }
            return None;
        }
        if !available {
            sample.needs_center = true;
            if was_active {
                self.held = None;
            }
            return None;
        }
        if sample.needs_center {
            return None;
        }
        if let Some(previous) = self.held.filter(|held| held.gamepad == gamepad) {
            let previous_strength = previous.direction.strength(sample.axes);
            if previous_strength >= STICK_RELEASE
                && (strength < STICK_ENGAGE || strength < previous_strength + STICK_SWITCH_MARGIN)
            {
                return None;
            }
        }
        if strength < STICK_ENGAGE {
            if was_active {
                self.held = None;
            }
            return None;
        }
        if let Some(previous) = self.held.filter(|held| held.gamepad != gamepad)
            && let Some(sample) = self.samples.get_mut(&previous.gamepad)
        {
            sample.needs_center = true;
        }
        self.held = Some(HeldStick {
            gamepad,
            direction: dominant,
            repeat_at: now.saturating_add(INITIAL_REPEAT),
        });
        Some(dominant)
    }

    pub(super) fn repeat(&mut self, now: Duration) -> Option<Direction> {
        let held = self.held.as_mut()?;
        if now < held.repeat_at {
            return None;
        }
        held.repeat_at = now.saturating_add(CONTINUOUS_REPEAT);
        Some(held.direction)
    }
}

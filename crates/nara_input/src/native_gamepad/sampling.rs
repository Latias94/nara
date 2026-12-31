//! Pure browser sampling decisions, also exercised on native test hosts.
use crate::{
    AxisValue, ButtonTransitionPhase, GamepadAxis, GamepadButton, GamepadInputKind,
    HapticCapability,
};
// https://w3c.github.io/gamepad/#remapping
pub(super) const BUTTONS: [GamepadButton; 17] = [
    GamepadButton::South,
    GamepadButton::East,
    GamepadButton::West,
    GamepadButton::North,
    GamepadButton::LeftShoulder,
    GamepadButton::RightShoulder,
    GamepadButton::LeftTrigger,
    GamepadButton::RightTrigger,
    GamepadButton::Select,
    GamepadButton::Start,
    GamepadButton::LeftThumb,
    GamepadButton::RightThumb,
    GamepadButton::DPadUp,
    GamepadButton::DPadDown,
    GamepadButton::DPadLeft,
    GamepadButton::DPadRight,
    GamepadButton::Mode,
];

#[derive(Default)]
pub(super) struct Samples {
    cursor: usize,
    pub(super) buttons: [bool; BUTTONS.len()],
    pub(super) axes: [AxisValue; 8],
}

impl Samples {
    fn change(&self, new: &Self, i: usize) -> Option<bool> {
        if i < BUTTONS.len() {
            return (self.buttons[i] != new.buttons[i]).then_some(!new.buttons[i]);
        }
        let j = i - BUTTONS.len();
        (self.axes[j] != new.axes[j]).then_some(new.axes[j] == AxisValue::ZERO)
    }
    pub(super) fn priority(&self, new: &Self) -> Option<bool> {
        (0..BUTTONS.len() + self.axes.len())
            .filter_map(|i| self.change(new, i))
            .max()
    }
    pub(super) fn next_change(&mut self, new: &Self, urgent: bool) -> Option<GamepadInputKind> {
        let count = BUTTONS.len() + self.axes.len();
        let i = (0..count)
            .map(|i| (i + self.cursor) % count)
            .find(|&i| self.change(new, i) == Some(urgent))?;
        self.cursor = (i + 1) % count;
        if i < BUTTONS.len() {
            self.buttons[i] = new.buttons[i];
            return Some(GamepadInputKind::Button {
                button: BUTTONS[i],
                phase: if new.buttons[i] {
                    ButtonTransitionPhase::Pressed
                } else {
                    ButtonTransitionPhase::Released
                },
            });
        }
        let j = i - BUTTONS.len();
        self.axes[j] = new.axes[j];
        Some(GamepadInputKind::Axis {
            axis: GamepadAxis::from_code(j as u16)?,
            value: new.axes[j],
        })
    }
}
pub(super) fn select_device(
    cursor: &mut u32,
    changes: impl Iterator<Item = (u32, bool)>,
) -> Option<(u32, bool)> {
    let selected = changes.min_by_key(|&(id, urgent)| (!urgent, id.wrapping_sub(*cursor)))?;
    *cursor = selected.0.wrapping_add(1);
    Some(selected)
}
#[derive(Clone, Copy)]
pub(super) struct Fingerprint {
    pub timestamp: f64,
    pub generation: u64,
    pub buttons: u32,
    pub axes: u32,
}
impl Fingerprint {
    pub(super) fn continues(self, next: Self) -> bool {
        self.generation == next.generation
            && self.buttons == next.buttons
            && self.axes == next.axes
            && !(self.timestamp.is_finite()
                && next.timestamp.is_finite()
                && self.timestamp > next.timestamp)
    }
}
#[derive(Default)]
pub(super) struct Retry(u8);
impl Retry {
    pub(super) fn due(&mut self, status: HapticCapability) -> bool {
        if status != HapticCapability::TemporarilyUnavailable {
            self.0 = 0;
            return false;
        }
        self.0 += 1;
        if self.0 < 30 {
            return false;
        }
        self.0 = 0;
        true
    }
}

/// A submitted play may be active even before its Promise settles. A reset
/// can only clear that uncertainty when the current command succeeds.
#[derive(Default)]
pub(super) struct Motor {
    desired: bool,
    in_flight: Option<bool>,
    confirmed: bool,
    uncertain: bool,
}
impl Motor {
    pub(super) fn submit(&mut self, playing: bool) {
        self.desired = playing;
        self.in_flight = Some(playing);
        self.uncertain |= playing;
    }
    pub(super) fn settle(&mut self, success: bool) {
        if let Some(playing) = self.in_flight.take()
            && success
        {
            self.confirmed = playing;
            self.uncertain = false;
        }
    }
    pub(super) fn request_stop(&mut self) -> bool {
        self.desired = false;
        self.needs_reset()
    }
    pub(super) fn needs_reset(&self) -> bool {
        !self.desired && self.in_flight != Some(false) && (self.uncertain || self.confirmed)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_event_budget_prioritizes_release_then_rotates_devices_and_controls() {
        let mut old = [Samples::default(), Samples::default()];
        let mut now = [Samples::default(), Samples::default()];
        let mut cursor = 0;
        old[1].buttons[0] = true;
        now[1].buttons[1] = true;
        now[0].axes[1] = AxisValue::new(0.9).unwrap();
        for (frame, expected) in [1, 0, 1, 0].into_iter().enumerate() {
            now[0].axes[0] = AxisValue::new(0.1 + frame as f32 * 0.01).unwrap();
            let (id, urgent) = select_device(
                &mut cursor,
                (0..2).filter_map(|i| old[i].priority(&now[i]).map(|u| (i as u32, u))),
            )
            .unwrap();
            assert_eq!(id, expected);
            let event = old[id as usize]
                .next_change(&now[id as usize], urgent)
                .unwrap();
            if frame == 0 {
                assert!(matches!(
                    event,
                    GamepadInputKind::Button {
                        phase: ButtonTransitionPhase::Released,
                        ..
                    }
                ));
            }
        }
        assert_eq!(old[0].axes[1], now[0].axes[1]);
    }
    #[test]
    fn layout_or_timestamp_reset_retires_a_reused_index() {
        let old = Fingerprint {
            generation: 1,
            timestamp: 8.,
            buttons: 17,
            axes: 4,
        };
        assert!(old.continues(Fingerprint {
            timestamp: 10.,
            ..old
        }));
        for next in [
            Fingerprint {
                timestamp: 1.,
                ..old
            },
            Fingerprint {
                generation: 2,
                timestamp: 10.,
                ..old
            },
            Fingerprint { buttons: 19, ..old },
            Fingerprint { axes: 5, ..old },
        ] {
            assert!(!old.continues(next));
        }
    }
    #[test]
    fn transient_failures_reprobe_once_per_backoff() {
        let mut retry = Retry::default();
        for i in 1..=90 {
            assert_eq!(
                retry.due(HapticCapability::TemporarilyUnavailable),
                i % 30 == 0
            );
        }
        for _ in 0..60 {
            assert!(!retry.due(HapticCapability::PermissionDenied));
        }
    }
}

#[test]
fn reset_is_owed_until_confirmation_even_if_play_is_in_flight() {
    for confirmed in [false, true] {
        let mut motor = Motor::default();
        motor.submit(true);
        if confirmed {
            motor.settle(true);
        }
        assert!(motor.request_stop());
        motor.submit(false);
        assert!(!motor.request_stop());
        motor.settle(false);
        let mut delay = Retry::default();
        for n in 1..=30 {
            assert!(motor.needs_reset());
            assert_eq!(delay.due(HapticCapability::TemporarilyUnavailable), n == 30);
        }
        motor.submit(false);
        motor.settle(true);
        assert!(!motor.request_stop());
    }
}

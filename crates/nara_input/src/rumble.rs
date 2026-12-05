use std::time::Duration;

use nara_ecs::bevy_ecs::message::Message;

use crate::InputSeatId;

/// The longest duration accepted for a single gamepad rumble pulse.
pub const MAX_GAMEPAD_RUMBLE_DURATION: Duration = Duration::from_secs(2);

/// A two-motor gamepad rumble request. Use the connection ID from [`crate::GamepadInput`]
/// to target one controller. `None` addresses all connected, routed controllers.
#[derive(Debug, Clone, Copy, PartialEq, Message)]
pub enum GamepadRumble {
    /// Replaces the current pulse on the eligible controllers. A silent or zero-duration pulse
    /// stops the current effect on the same target.
    Pulse {
        gamepad: Option<u64>,
        strong: f32,
        weak: f32,
        duration: Duration,
    },
    /// Replaces a pulse on the connected controllers currently assigned to this seat.
    PulseForSeat {
        seat: InputSeatId,
        strong: f32,
        weak: f32,
        duration: Duration,
    },
    /// Stops playback for the specified controller, or for every controller with `None`.
    Stop { gamepad: Option<u64> },
}

impl GamepadRumble {
    /// Creates a seat-routed pulse with low- and high-frequency motor strengths.
    #[must_use]
    pub const fn request_for_seat(
        seat: InputSeatId,
        low: f32,
        high: f32,
        duration: Duration,
    ) -> Self {
        Self::PulseForSeat {
            seat,
            strong: low,
            weak: high,
            duration,
        }
    }

    /// Clamps each motor to `0.0..=1.0`, treats NaN as zero, and caps the duration at
    /// [`MAX_GAMEPAD_RUMBLE_DURATION`]. Preserves the command variant and target.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        match &mut self {
            Self::Pulse {
                strong,
                weak,
                duration,
                ..
            }
            | Self::PulseForSeat {
                strong,
                weak,
                duration,
                ..
            } => {
                *strong = motor_strength(*strong);
                *weak = motor_strength(*weak);
                *duration = (*duration).min(MAX_GAMEPAD_RUMBLE_DURATION);
            }
            Self::Stop { .. } => {}
        }
        self
    }
}

fn motor_strength(strength: f32) -> f32 {
    if strength.is_nan() {
        0.0
    } else {
        strength.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use nara_app::App;
    use nara_ecs::bevy_ecs::message::Messages;

    use super::*;
    use crate::InputPlugin;

    #[test]
    fn rumble_normalizes_pulses_and_preserves_stop() {
        let pulse = GamepadRumble::Pulse {
            gamepad: Some(7),
            strong: f32::INFINITY,
            weak: f32::NAN,
            duration: Duration::MAX,
        };
        assert_eq!(
            pulse.normalized(),
            GamepadRumble::Pulse {
                gamepad: Some(7),
                strong: 1.0,
                weak: 0.0,
                duration: MAX_GAMEPAD_RUMBLE_DURATION,
            }
        );
        let pulse = GamepadRumble::Pulse {
            gamepad: None,
            strong: -0.25,
            weak: 0.375,
            duration: Duration::ZERO,
        };
        assert_eq!(motor_strength(f32::NEG_INFINITY), 0.0);
        assert_eq!(
            pulse.normalized(),
            GamepadRumble::Pulse {
                gamepad: None,
                strong: 0.0,
                weak: 0.375,
                duration: Duration::ZERO,
            }
        );
        let stop = GamepadRumble::Stop { gamepad: Some(7) };
        assert_eq!(stop.normalized(), stop);
    }

    #[test]
    fn rumble_messages_are_available_in_a_headless_app() {
        let mut app = App::new();
        app.add_plugin(InputPlugin).unwrap();
        app.add_message::<GamepadRumble>().unwrap();
        let mut cursor = app
            .world()
            .resource::<Messages<GamepadRumble>>()
            .get_cursor();
        let requests = [
            GamepadRumble::Pulse {
                gamepad: None,
                strong: 1.5,
                weak: 0.5,
                duration: Duration::from_millis(120),
            },
            GamepadRumble::Stop { gamepad: None },
        ];
        for request in requests {
            assert!(app.world_mut().unwrap().write_message(request).is_some());
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(
            cursor
                .read(app.world().resource::<Messages<GamepadRumble>>())
                .copied()
                .eq(requests)
        );
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert!(app.world().resource::<Messages<GamepadRumble>>().is_empty());
    }
}

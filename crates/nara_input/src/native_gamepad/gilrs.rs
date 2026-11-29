use std::{
    panic::catch_unwind,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use ::gilrs::{
    Axis, EventType, Filter, Gamepad, Gilrs, GilrsBuilder,
    ev::filter::{axis_dpad_to_button, deadzone},
};

use super::{
    BackendEvent, BackendOwnership, DeviceInfo, GamepadPlugin, controls, rumble::NativeRumble,
};
use crate::{AxisValue, ButtonTransitionPhase, GamepadInputKind};

pub(super) type DeviceId = ::gilrs::GamepadId;

static PROCESS_BACKEND_CLAIMED: AtomicBool = AtomicBool::new(false);

pub(super) struct Backend {
    pub(super) gilrs: Gilrs,
    pub(super) rumble: NativeRumble,
    force_feedback: bool,
}

impl Backend {
    pub(super) fn open(config: GamepadPlugin) -> Result<Self, String> {
        let force_feedback = match config.ownership {
            BackendOwnership::Reusable if cfg!(windows) => false,
            BackendOwnership::Reusable => {
                return Err(
                    "the native backend requires process ownership on this platform".into(),
                );
            }
            BackendOwnership::Process { force_feedback } => {
                if PROCESS_BACKEND_CLAIMED.swap(true, Ordering::Relaxed) {
                    return Err("a process-owned native backend was already started".into());
                }
                force_feedback
            }
        };
        // Native handler registration and worker creation can panic inside Gilrs.
        let gilrs = catch_unwind(|| {
            GilrsBuilder::new()
                .with_force_feedback(force_feedback)
                .with_default_filters(false)
                .set_update_state(false)
                .build()
                .map_err(|error| error.to_string())
        })
        .map_err(|_| "Gilrs panicked during initialization".to_owned())??;
        Ok(Self {
            gilrs,
            rumble: NativeRumble::default(),
            force_feedback,
        })
    }

    pub(super) fn connected(&self) -> impl Iterator<Item = DeviceInfo> + '_ {
        self.gilrs
            .gamepads()
            .map(|(_, gamepad)| device_info(gamepad, self.force_feedback))
    }

    pub(super) fn next_event(&mut self) -> Option<BackendEvent> {
        let raw = self.gilrs.next_event()?;
        // A native trigger axis is centered at zero and rests at -1 in Gilrs.
        // A button mapped to that axis already reports 0 on release.
        let analog_trigger = matches!(
            raw.event,
            EventType::AxisChanged(Axis::LeftZ | Axis::RightZ, _, code)
                if self.gilrs.gamepad(raw.id).deadzone(code).is_some()
        );
        let event = if analog_trigger {
            Some(raw)
        } else {
            Some(raw)
                .filter_ev(&axis_dpad_to_button, &mut self.gilrs)
                .filter_ev(&deadzone, &mut self.gilrs)
        };
        let Some(event) = event else {
            return Some(BackendEvent::Skipped);
        };
        self.gilrs.update(&event);
        Some(match event.event {
            EventType::Connected => self
                .gilrs
                .connected_gamepad(event.id)
                .map_or(BackendEvent::Skipped, |gamepad| {
                    BackendEvent::Connected(device_info(gamepad, self.force_feedback))
                }),
            EventType::Disconnected => BackendEvent::Disconnected(event.id),
            sample => gamepad_sample(sample, analog_trigger)
                .map_or(BackendEvent::Skipped, |kind| {
                    BackendEvent::Input(event.id, kind)
                }),
        })
    }

    pub(super) fn finish_poll(&mut self) {
        self.gilrs.inc();
    }

    pub(super) fn stop_rumble(&mut self, gamepad: u64) {
        self.rumble.stop(gamepad);
    }

    pub(super) fn stop_output(&mut self) -> Option<Duration> {
        self.rumble.close().then_some(super::rumble::FF_CLOSE_GRACE)
    }
}

fn device_info(gamepad: Gamepad<'_>, force_feedback: bool) -> DeviceInfo {
    DeviceInfo {
        id: gamepad.id(),
        name: gamepad.name().chars().take(128).collect(),
        supports_rumble: force_feedback && gamepad.is_ff_supported(),
    }
}

pub(super) fn gamepad_sample(event: EventType, analog_trigger: bool) -> Option<GamepadInputKind> {
    match event {
        EventType::ButtonPressed(button, _) => Some(GamepadInputKind::Button {
            button: controls::button_from_native(button)?,
            phase: ButtonTransitionPhase::Pressed,
        }),
        EventType::ButtonReleased(button, _) => Some(GamepadInputKind::Button {
            button: controls::button_from_native(button)?,
            phase: ButtonTransitionPhase::Released,
        }),
        EventType::AxisChanged(axis, value, _) => {
            let value = AxisValue::new(value).ok()?;
            let value = if analog_trigger {
                let normalized = (value.get() + 1.0) * 0.5;
                // Gilrs offsets the bottom sample by one step for odd native spans such as 255.
                if normalized <= 1.0 / 256.0 {
                    AxisValue::ZERO
                } else {
                    AxisValue::new(normalized).ok()?
                }
            } else {
                value
            };
            Some(GamepadInputKind::Axis {
                axis: controls::axis_from_native(axis)?,
                value,
            })
        }
        _ => None,
    }
}

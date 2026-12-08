use std::{
    panic::catch_unwind,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use ::gilrs::{
    Axis, EventType, Filter, Gamepad, Gilrs, GilrsBuilder,
    ev::filter::{axis_dpad_to_button, deadzone},
};
use nara_app::RuntimeCloseProgress;

use super::rumble::Pulse;
use super::{BackendEvent, BackendOwnership, DeviceInfo, GamepadDevice, GamepadPlugin, controls};
use crate::{AxisValue, ButtonTransitionPhase, GamepadInputKind, GamepadLayout};

mod rumble;
use rumble::{FF_CLOSE_GRACE, NativeRumble};

pub(super) type DeviceId = ::gilrs::GamepadId;

static PROCESS_BACKEND_CLAIMED: AtomicBool = AtomicBool::new(false);

pub(super) struct Backend {
    pub(super) gilrs: Gilrs,
    rumble: NativeRumble,
    force_feedback: bool,
    close_after: Option<Instant>,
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
            BackendOwnership::Process { force_feedback } => force_feedback,
        };
        let claim_process = cfg!(target_os = "linux") || force_feedback;
        if claim_process && PROCESS_BACKEND_CLAIMED.swap(true, Ordering::Relaxed) {
            return Err("a process-owned native backend was already started".into());
        }
        // Native handler registration and worker creation can panic inside Gilrs.
        let gilrs = match catch_unwind(|| {
            GilrsBuilder::new()
                .with_force_feedback(force_feedback)
                .with_default_filters(false)
                .set_update_state(false)
                .build()
                .map_err(Box::new)
        }) {
            Ok(Ok(gilrs)) => gilrs,
            Ok(Err(error)) => {
                // The dummy backend may have started the force-feedback worker. All other
                // build errors in this Gilrs version precede process-owned worker creation.
                let worker_started =
                    force_feedback && matches!(error.as_ref(), ::gilrs::Error::NotImplemented(_));
                if claim_process && !worker_started {
                    PROCESS_BACKEND_CLAIMED.store(false, Ordering::Relaxed);
                }
                return Err(error.to_string());
            }
            // Gilrs may panic after spawning a worker that only stops at process exit.
            Err(_) => return Err("Gilrs panicked during initialization".into()),
        };
        Ok(Self {
            gilrs,
            rumble: NativeRumble::default(),
            force_feedback,
            close_after: None,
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
        let stick = matches!(
            raw.event,
            EventType::AxisChanged(
                Axis::LeftStickX | Axis::LeftStickY | Axis::RightStickX | Axis::RightStickY,
                _,
                _
            )
        );
        // Calibration and rebinding need the normalized stick sample before Gilrs rounds it
        // into its hardware dead zone. Keep the D-pad and digital mappings on their usual path.
        let event = if analog_trigger || stick {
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

    pub(super) fn update_rumble(&mut self, device: &GamepadDevice, pulse: Option<Pulse>) {
        if let Some(pulse) = pulse {
            self.rumble.play(&mut self.gilrs, device, pulse);
        }
    }

    pub(super) fn stop_rumble(&mut self, device: &GamepadDevice) {
        self.rumble.stop(device.id());
    }

    pub(super) fn stop_all_rumble(&mut self) {
        self.rumble.stop_all();
    }

    pub(super) fn begin_stop_output(&mut self) {
        self.close_after = self.rumble.close().then(|| Instant::now() + FF_CLOSE_GRACE);
    }

    pub(super) fn poll_stop_output(&mut self) -> RuntimeCloseProgress {
        if self
            .close_after
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            RuntimeCloseProgress::Pending
        } else {
            RuntimeCloseProgress::Complete
        }
    }
}

fn device_info(gamepad: Gamepad<'_>, force_feedback: bool) -> DeviceInfo {
    let stick_dz = |axis| {
        gamepad
            .axis_code(axis)
            .and_then(|code| gamepad.deadzone(code))
            .filter(|dz| dz.is_finite() && *dz > 0.0 && *dz < 1.0)
            .unwrap_or(0.0)
    };
    DeviceInfo {
        id: gamepad.id(),
        name: gamepad.name().chars().take(128).collect(),
        layout: GamepadLayout::from_name_and_vendor(gamepad.name(), gamepad.vendor_id()),
        supports_rumble: force_feedback && gamepad.is_ff_supported(),
        hardware_deadzones: [
            stick_dz(Axis::LeftStickX),
            stick_dz(Axis::LeftStickY),
            stick_dz(Axis::RightStickX),
            stick_dz(Axis::RightStickY),
        ],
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

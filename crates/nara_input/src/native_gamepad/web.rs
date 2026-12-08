use std::collections::BTreeMap;

use wasm_bindgen::JsCast;
use web_sys::{Gamepad, GamepadButton as WebButton, GamepadMappingType, Navigator};

use super::{BackendEvent, DeviceInfo, GamepadPlugin, MAX_DEVICES};
use crate::{
    AxisValue, ButtonTransitionPhase, GamepadAxis, GamepadButton, GamepadInputKind, GamepadLayout,
};

pub(super) type DeviceId = u32;

// https://w3c.github.io/gamepad/#remapping
const BUTTONS: [GamepadButton; 17] = [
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
struct Samples {
    buttons: [bool; BUTTONS.len()],
    axes: [AxisValue; 8],
}

impl Samples {
    fn read(gamepad: &Gamepad) -> Self {
        let mut samples = Self::default();
        let axes = gamepad.axes();
        for (index, direction) in [1.0, -1.0, 1.0, -1.0].into_iter().enumerate() {
            let value = axes.get(index as u32).as_f64().unwrap_or_default() as f32;
            samples.axes[index] = sample_axis(value * direction, -1.0);
        }
        let buttons = gamepad.buttons();
        for (index, pressed) in samples.buttons.iter_mut().enumerate() {
            if let Ok(button) = buttons.get(index as u32).dyn_into::<WebButton>() {
                *pressed = button.pressed();
                if let 6 | 7 = index {
                    samples.axes[index - 2] = sample_axis(button.value() as f32, 0.0);
                }
            }
        }
        let pressed = |index: usize| f32::from(u8::from(samples.buttons[index]));
        samples.axes[6] = AxisValue::new(pressed(15) - pressed(14)).unwrap_or_default();
        samples.axes[7] = AxisValue::new(pressed(12) - pressed(13)).unwrap_or_default();
        samples
    }

    fn next_change(&mut self, snapshot: &Self) -> Option<GamepadInputKind> {
        for (index, pressed) in snapshot.buttons.iter().copied().enumerate() {
            if self.buttons[index] != pressed {
                self.buttons[index] = pressed;
                return Some(GamepadInputKind::Button {
                    button: BUTTONS[index],
                    phase: if pressed {
                        ButtonTransitionPhase::Pressed
                    } else {
                        ButtonTransitionPhase::Released
                    },
                });
            }
        }
        for (index, value) in snapshot.axes.iter().copied().enumerate() {
            if self.axes[index] != value {
                self.axes[index] = value;
                return Some(GamepadInputKind::Axis {
                    axis: GamepadAxis::from_code(index as u16)?,
                    value,
                });
            }
        }
        None
    }
}

fn sample_axis(value: f32, min: f32) -> AxisValue {
    if value.is_finite() {
        AxisValue::new(value.clamp(min, 1.0)).unwrap_or_default()
    } else {
        AxisValue::ZERO
    }
}

struct Snapshot {
    name: String,
    samples: Samples,
}

pub(super) struct Backend {
    navigator: Navigator,
    current: BTreeMap<DeviceId, Snapshot>,
    emitted: BTreeMap<DeviceId, Snapshot>,
}

impl Backend {
    pub(super) fn open(_config: GamepadPlugin) -> Result<Self, String> {
        let navigator = web_sys::window()
            .ok_or("the browser gamepad provider requires a window")?
            .navigator();
        navigator
            .get_gamepads()
            .map_err(|_| "Navigator.getGamepads is unavailable")?;
        Ok(Self {
            navigator,
            current: BTreeMap::new(),
            emitted: BTreeMap::new(),
        })
    }

    pub(super) fn begin_poll(&mut self) {
        let Ok(devices) = self.navigator.get_gamepads() else {
            return;
        };
        self.current.clear();
        self.current.extend(
            devices
                .iter()
                .filter_map(|value| value.dyn_into::<Gamepad>().ok())
                .filter(|pad| pad.connected() && pad.mapping() == GamepadMappingType::Standard)
                .take(MAX_DEVICES)
                .map(|pad| {
                    (
                        pad.index(),
                        Snapshot {
                            name: pad.id(),
                            samples: Samples::read(&pad),
                        },
                    )
                }),
        );
    }

    pub(super) fn connected(&self) -> impl Iterator<Item = DeviceInfo> + '_ {
        self.current
            .iter()
            .map(|(&id, pad)| device_info(id, &pad.name))
    }

    pub(super) fn next_event(
        &mut self,
        accepts_input: impl Fn(DeviceId) -> bool,
    ) -> Option<BackendEvent> {
        // Browser indices can be reused by another controller. Retire the old connection first.
        let disconnected = self.emitted.iter().find_map(|(&id, previous)| {
            self.current
                .get(&id)
                .is_none_or(|current| previous.name != current.name)
                .then_some(id)
        });
        if let Some(id) = disconnected {
            self.emitted.remove(&id);
            return Some(BackendEvent::Disconnected(id));
        }
        for (&id, pad) in &self.current {
            if let std::collections::btree_map::Entry::Vacant(entry) = self.emitted.entry(id) {
                entry.insert(Snapshot {
                    name: pad.name.clone(),
                    samples: Samples::default(),
                });
                return Some(BackendEvent::Connected(device_info(id, &pad.name)));
            }
        }
        // Keep connection observations for the inventory, but spend the input budget only on
        // admitted, routed controllers. A newly routed controller replays its current state.
        for (&id, pad) in &self.current {
            if accepts_input(id)
                && let Some(previous) = self.emitted.get_mut(&id)
                && let Some(kind) = previous.samples.next_change(&pad.samples)
            {
                return Some(BackendEvent::Input(id, kind));
            }
        }
        None
    }

    pub(super) fn reset_samples(&mut self, id: DeviceId) {
        if let Some(pad) = self.emitted.get_mut(&id) {
            pad.samples = Samples::default();
        }
    }
}

fn device_info(id: DeviceId, name: &str) -> DeviceInfo {
    DeviceInfo {
        id,
        name: name.chars().take(128).collect(),
        layout: GamepadLayout::from_name_and_vendor(name, None),
        supports_rumble: false,
        hardware_deadzones: [0.0; 4],
    }
}

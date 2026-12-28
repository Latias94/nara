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
    pad: Gamepad,
    name: String,
    samples: Samples,
}

pub(super) struct Backend {
    navigator: Navigator,
    effects: BTreeMap<DeviceId, Effect>,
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
            effects: BTreeMap::new(),
            current: BTreeMap::new(),
            emitted: BTreeMap::new(),
        })
    }

    pub(super) fn begin_poll(&mut self) {
        self.current.clear();
        let Ok(devices) = self.navigator.get_gamepads() else {
            return;
        };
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
                            pad,
                        },
                    )
                }),
        );
    }

    pub(super) fn connected(&self) -> impl Iterator<Item = DeviceInfo> + '_ {
        self.current.iter().map(|(&id, pad)| device_info(id, pad))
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
                    pad: pad.pad.clone(),
                });
                return Some(BackendEvent::Connected(device_info(id, pad)));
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

fn device_info(id: DeviceId, snapshot: &Snapshot) -> DeviceInfo {
    let name = &snapshot.name;
    DeviceInfo {
        id,
        name: name.chars().take(128).collect(),
        layout: GamepadLayout::from_name_and_vendor(name, None),
        supports_rumble: actuator(&snapshot.pad).is_ok(),
        hardware_deadzones: [0.0; 4],
    }
}
use super::{GamepadDevice, rumble::Pulse};
use crate::HapticCapability as Capability;
use std::{cell::Cell, rc::Rc};
use wasm_bindgen::{JsValue, closure::Closure};
use web_sys::js_sys::{Function, Object, Reflect};

fn failure(error: JsValue) -> Capability {
    match Reflect::get(&error, &"name".into())
        .ok()
        .and_then(|v| v.as_string())
        .as_deref()
    {
        Some("SecurityError" | "NotAllowedError") => Capability::PermissionDenied,
        Some("NotSupportedError") => Capability::Unsupported,
        Some("InvalidStateError" | "AbortError") => Capability::TemporarilyUnavailable,
        _ => Capability::Failed,
    }
}
fn method(object: &JsValue, name: &str) -> Result<Function, Capability> {
    Reflect::get(object, &name.into())
        .map_err(failure)?
        .dyn_into()
        .map_err(|_| Capability::Unsupported)
}
fn actuator(pad: &Gamepad) -> Result<JsValue, Capability> {
    let a = Reflect::get(pad, &"vibrationActuator".into()).map_err(failure)?;
    if !a.is_object() {
        return Err(Capability::Unsupported);
    }
    method(&a, "playEffect")?;
    let effects = Reflect::get(&a, &"effects".into()).map_err(failure)?;
    if !effects.is_undefined()
        && !effects.is_null()
        && !method(&effects, "includes")?
            .call1(&effects, &"dual-rumble".into())
            .map_err(failure)?
            .is_truthy()
    {
        return Err(Capability::Unsupported);
    }
    Ok(a)
}
struct Effect {
    connection: u64,
    actuator: JsValue,
    status: Rc<Cell<Capability>>,
    playing: bool,
}
impl Effect {
    fn send(&mut self, pulse: Option<Pulse>) {
        // Each command gets a new cell. A stale rejection can only reach its own generation.
        self.status = Rc::new(Cell::new(Capability::Available));
        self.playing = pulse.is_some();
        if let Err(error) = self.try_send(pulse) {
            self.status.set(error);
        }
    }
    fn try_send(&self, pulse: Option<Pulse>) -> Result<(), Capability> {
        let a = &self.actuator;
        let result = if pulse.is_none()
            && let Ok(reset) = method(a, "reset")
        {
            reset.call0(a)
        } else {
            let options = Object::new();
            for (name, value) in [
                (
                    "duration",
                    pulse.map_or(0., |p| p.duration.as_secs_f64() * 1000.),
                ),
                ("strongMagnitude", pulse.map_or(0., |p| p.strong as f64)),
                ("weakMagnitude", pulse.map_or(0., |p| p.weak as f64)),
                ("startDelay", 0.),
            ] {
                Reflect::set(&options, &name.into(), &value.into()).map_err(failure)?;
            }
            method(a, "playEffect")?.call2(a, &"dual-rumble".into(), &options)
        }
        .map_err(failure)?;
        if result.is_object() {
            let status = Rc::downgrade(&self.status);
            let reject = Closure::<dyn FnMut(JsValue)>::new(move |error| {
                if let Some(current) = status.upgrade() {
                    current.set(failure(error));
                }
            });
            method(&result, "catch")?
                .call1(&result, &reject.into_js_value())
                .map_err(failure)?;
        }
        Ok(())
    }
}
impl Backend {
    pub(super) fn capability(&mut self, d: &GamepadDevice) -> Capability {
        let Some(snapshot) = self.emitted.get(&d.native) else {
            return Capability::Unknown;
        };
        if let Some(effect) = self.effects.get(&d.native)
            && effect.connection == d.id()
        {
            return effect.status.get();
        }
        let actuator = match actuator(&snapshot.pad) {
            Ok(a) => a,
            Err(c) => return c,
        };
        self.effects.insert(
            d.native,
            Effect {
                connection: d.id(),
                actuator,
                status: Rc::new(Cell::new(Capability::Available)),
                playing: false,
            },
        );
        Capability::Available
    }
    pub(super) fn update_rumble(&mut self, d: &GamepadDevice, pulse: Option<Pulse>) {
        if pulse.is_some()
            && let Some(effect) = self.effects.get_mut(&d.native)
            && effect.connection == d.id()
        {
            effect.send(pulse);
        }
    }
    pub(super) fn stop_rumble(&mut self, d: &GamepadDevice) {
        if let Some(effect) = self.effects.get_mut(&d.native)
            && effect.connection == d.id()
            && effect.playing
        {
            if effect.status.get() == Capability::Available {
                effect.send(None);
            }
        }
    }
    pub(super) fn retire(&mut self, d: &GamepadDevice) {
        self.effects.remove(&d.native);
    }
    pub(super) fn begin_stop_output(&mut self) {
        for effect in self.effects.values_mut().filter(|e| e.playing) {
            if effect.status.get() == Capability::Available {
                effect.send(None);
            }
        }
    }
}

use std::collections::BTreeMap;

use wasm_bindgen::JsCast;
use web_sys::{Gamepad, GamepadButton as WebButton, GamepadMappingType, Navigator};

use super::{BackendEvent, DeviceInfo, GamepadPlugin, MAX_DEVICES};
use crate::{AxisValue, GamepadLayout};

pub(super) type DeviceId = u32;

use super::sampling::{Fingerprint, Retry, Samples, select_device};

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
    fingerprint: Fingerprint,
}

pub(super) struct Backend {
    navigator: Navigator,
    changes: ConnectionEvents,
    cursor: u32,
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
            changes: ConnectionEvents::install()?,
            cursor: 0,
            effects: BTreeMap::new(),
            current: BTreeMap::new(),
            emitted: BTreeMap::new(),
        })
    }

    pub(super) fn begin_poll(&mut self) {
        let Ok(devices) = self.navigator.get_gamepads() else {
            return;
        };
        self.current.clear();
        let mut changes = self.changes.generations.borrow_mut();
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
                            fingerprint: Fingerprint {
                                generation: changes.get(&pad.index()).copied().unwrap_or_default(),
                                timestamp: pad.timestamp(),
                                buttons: pad.buttons().length(),
                                axes: pad.axes().length(),
                            },
                            samples: Samples::read(&pad),
                            pad,
                        },
                    )
                }),
        );
        changes.retain(|id, _| self.current.contains_key(id));
        for (id, previous) in &mut self.emitted {
            if let Some(current) = self.current.get(id)
                && previous.name == current.name
                && previous.fingerprint.continues(current.fingerprint)
            {
                previous.fingerprint = current.fingerprint;
                previous.pad = current.pad.clone();
            }
        }
    }

    pub(super) fn connected(&self) -> impl Iterator<Item = DeviceInfo> + '_ {
        self.current.iter().map(|(&id, pad)| device_info(id, pad))
    }

    pub(super) fn snapshot(
        &self,
        id: DeviceId,
    ) -> impl Iterator<Item = crate::GamepadInputKind> + '_ {
        let mut neutral = Samples::default();
        std::iter::from_fn(move || neutral.next_change(&self.emitted.get(&id)?.samples, false))
    }

    pub(super) fn collect(&mut self, pending: &mut super::dispatcher::Dispatcher, _budget: usize) {
        // Drain all observed transitions before the next snapshot overwrites them.
        pending.collect_from(
            MAX_DEVICES * (2 + super::sampling::BUTTONS.len() + 8),
            || self.next_event(),
        );
    }
    fn next_event(&mut self) -> Option<BackendEvent> {
        // Browser indices can be reused by another controller. Retire the old connection first.
        let disconnected = self.emitted.iter().find_map(|(&id, previous)| {
            self.current
                .get(&id)
                .is_none_or(|current| {
                    previous.name != current.name
                        || !previous.fingerprint.continues(current.fingerprint)
                })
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
                    fingerprint: pad.fingerprint,
                    samples: Samples::default(),
                    pad: pad.pad.clone(),
                });
                return Some(BackendEvent::Connected(device_info(id, pad)));
            }
        }
        // Compare against the last observation, independent of delivery.
        let (id, urgent) = select_device(
            &mut self.cursor,
            self.current.iter().filter_map(|(&id, pad)| {
                let old = self.emitted.get(&id)?;
                old.samples
                    .priority(&pad.samples)
                    .map(|priority| (id, priority))
            }),
        )?;
        let kind = self
            .emitted
            .get_mut(&id)?
            .samples
            .next_change(&self.current[&id].samples, urgent)?;
        Some(BackendEvent::Input(id, kind))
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
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use wasm_bindgen::{JsValue, closure::Closure};
use web_sys::js_sys::{Function, Object, Reflect};

// One listener per connection event. Removal precedes dropping the JS callbacks.
struct ConnectionEvents {
    generations: Rc<RefCell<BTreeMap<u32, u64>>>,
    listeners: Vec<(&'static str, Closure<dyn FnMut(JsValue)>)>,
    window: web_sys::Window,
}
impl ConnectionEvents {
    fn install() -> Result<Self, String> {
        let window = web_sys::window().ok_or("missing browser window")?;
        let mut events = Self {
            window,
            generations: Default::default(),
            listeners: Vec::new(),
        };
        for name in ["gamepadconnected", "gamepaddisconnected"] {
            let generations = events.generations.clone();
            let callback = Closure::<dyn FnMut(JsValue)>::new(move |event: JsValue| {
                if let Ok(value) = Reflect::get(&event, &"gamepad".into())
                    && let Ok(pad) = value.dyn_into::<Gamepad>()
                {
                    let mut generations = generations.borrow_mut();
                    let generation = generations.entry(pad.index()).or_default();
                    *generation = generation.wrapping_add(1);
                }
            });
            events
                .window
                .add_event_listener_with_callback(name, callback.as_ref().unchecked_ref())
                .map_err(|_| "gamepad event registration failed")?;
            events.listeners.push((name, callback));
        }
        Ok(events)
    }
}
impl Drop for ConnectionEvents {
    fn drop(&mut self) {
        for (name, callback) in &self.listeners {
            let _ = self
                .window
                .remove_event_listener_with_callback(name, callback.as_ref().unchecked_ref());
        }
    }
}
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
type PromiseCallbacks =
    Rc<RefCell<Option<(Closure<dyn FnMut(JsValue)>, Closure<dyn FnMut(JsValue)>)>>>;

struct Effect {
    connection: u64,
    actuator: JsValue,
    status: Capability,
    motor: super::sampling::Motor,
    completion: Rc<Cell<Option<Result<(), Capability>>>>,
    callbacks: Option<PromiseCallbacks>,
    retry: Retry,
}
impl Drop for Effect {
    fn drop(&mut self) {
        self.release_callbacks();
    }
}
impl Effect {
    fn release_callbacks(&mut self) {
        if let Some(pair) = self.callbacks.take()
            && let Some((resolve, reject)) = pair.take()
        {
            // Break the Rc self-cycle on supersede or drop while transferring JS
            // ownership (mirroring `JsFuture::drop`) so a late settlement cannot trap.
            let _ = resolve.into_js_value();
            let _ = reject.into_js_value();
        }
    }
    fn send(&mut self, pulse: Option<Pulse>) {
        // Each command gets a new cell. A stale rejection can only reach its own generation.
        self.release_callbacks();
        self.completion = Default::default();
        self.motor.submit(pulse.is_some());
        if let Err(error) = self.try_send(pulse) {
            self.completion.set(Some(Err(error)));
        }
        self.settle();
    }
    fn settle(&mut self) {
        if let Some(result) = self.completion.take() {
            self.callbacks = None;
            self.motor.settle(result.is_ok());
            self.status = match result {
                Err(Capability::Failed) if self.motor.needs_reset() => {
                    Capability::TemporarilyUnavailable
                }
                Err(error) => error,
                Ok(()) => Capability::Available,
            };
        }
    }
    fn stop(&mut self) {
        self.settle();
        if self.motor.request_stop() && self.status == Capability::Available {
            self.send(None);
        }
    }
    fn try_send(&mut self, pulse: Option<Pulse>) -> Result<(), Capability> {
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
            let then = method(&result, "then")?;
            // Keep the pair alive only until the first settlement. The JS references
            // passed to then do not own the Rust closures, even without weak refs.
            let callbacks = Rc::new(RefCell::new(None));
            let on_resolve = callbacks.clone();
            let pending = Rc::downgrade(&self.completion);
            let resolve = Closure::<dyn FnMut(JsValue)>::new(move |value: JsValue| {
                on_resolve.take();
                if let Some(cell) = pending.upgrade() {
                    cell.set(Some(if value.as_string().as_deref() == Some("preempted") {
                        Err(Capability::TemporarilyUnavailable)
                    } else {
                        Ok(())
                    }));
                }
            });
            let pending = Rc::downgrade(&self.completion);
            let on_reject = callbacks.clone();
            let reject = Closure::<dyn FnMut(JsValue)>::new(move |error| {
                on_reject.take();
                if let Some(cell) = pending.upgrade() {
                    cell.set(Some(Err(failure(error))));
                }
            });
            // Release the borrow before calling JS, including synchronous thenables.
            let resolve_js: JsValue = resolve.as_ref().clone();
            let reject_js: JsValue = reject.as_ref().clone();
            callbacks.replace(Some((resolve, reject)));
            if let Err(error) = then.call2(&result, &resolve_js, &reject_js) {
                callbacks.take();
                return Err(failure(error));
            }
            if callbacks.borrow().is_some() {
                self.callbacks = Some(callbacks);
            }
        } else {
            self.completion.set(Some(Ok(())));
        }
        Ok(())
    }
}
impl Backend {
    pub(super) fn capability(&mut self, d: &GamepadDevice, live: bool) -> Capability {
        let Some(snapshot) = self.emitted.get(&d.native) else {
            return Capability::Unknown;
        };
        if let Some(effect) = self.effects.get_mut(&d.native)
            && effect.connection == d.id()
        {
            effect.settle();
            let status = effect.status;
            if !live || !effect.retry.due(status) {
                return status;
            }
            // Re-probe on a bounded poll cadence, with a new command cell so
            // late Promise rejection cannot poison the recovered actuator.
            match actuator(&snapshot.pad) {
                Ok(actuator) => {
                    effect.actuator = actuator;
                    effect.status = Capability::Available;
                    if effect.motor.needs_reset() {
                        effect.send(None);
                    }
                }
                Err(error) => effect.status = error,
            }
            return effect.status;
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
                status: Capability::Available,
                motor: Default::default(),
                completion: Default::default(),
                callbacks: None,
                retry: Retry::default(),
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
        {
            effect.stop();
        }
    }
    pub(super) fn retire(&mut self, d: &GamepadDevice) {
        self.effects.remove(&d.native);
    }
    pub(super) fn begin_stop_output(&mut self) {
        for effect in self.effects.values_mut() {
            effect.stop();
        }
    }
}

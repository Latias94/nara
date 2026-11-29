use std::{collections::BTreeSet, time::Duration};

use ::gilrs::{Gilrs, ff};
use nara_app::AppExitRequests;
use nara_ecs::{NonSendMut, Res, bevy_ecs::message::MessageReader};

use super::{GamepadDevice, GamepadDevices, MAX_DEVICES, NativeGamepads, gilrs::Backend, warn};
use crate::{GamepadRumble, InputEdge, InputEdgeKind, InputFrame, InputWindowEvent, InputWindowId};

// Gilrs 0.11.2 drives force feedback on a 50 ms tick and does not acknowledge Stop.
pub(super) const FF_CLOSE_GRACE: Duration = Duration::from_millis(100);

pub(super) fn apply_native_rumble(
    native: NonSendMut<NativeGamepads>,
    devices: Res<GamepadDevices>,
    frame: Res<InputFrame>,
    exit: Res<AppExitRequests>,
    mut messages: MessageReader<GamepadRumble>,
) {
    let mut native = native.0.borrow_mut();
    let Some(Backend { gilrs, rumble, .. }) = native
        .backend
        .as_mut()
        .filter(|backend| !backend.rumble.disabled)
    else {
        messages.clear();
        return;
    };
    rumble.focus.observe(frame.edges());
    if exit.requested().is_some() {
        rumble.stop_all();
        messages.clear();
        return;
    }

    let devices = devices.connected();
    let pending = pending_requests(
        devices.iter().map(GamepadDevice::id),
        messages.read().copied(),
    );
    for (device, request) in devices.iter().zip(pending) {
        let permitted = device.supports_rumble()
            && device
                .emitted_route
                .is_some_and(|route| rumble.focus.permits(route.window));
        match (permitted, request) {
            (false, _) | (_, Some(Request::Stop)) => rumble.stop(device.id()),
            (true, Some(Request::Play(pulse))) => rumble.play(gilrs, device, pulse),
            (true, None) => (),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Pulse {
    strong: f32,
    weak: f32,
    duration: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Request {
    Play(Pulse),
    Stop,
}

fn pending_requests(
    connected: impl ExactSizeIterator<Item = u64>,
    requests: impl Iterator<Item = GamepadRumble>,
) -> impl Iterator<Item = Option<Request>> {
    let count = connected.len();
    let mut pending = [(0, None); MAX_DEVICES];
    let targets = &mut pending[..count];
    for (entry, id) in targets.iter_mut().zip(connected) {
        entry.0 = id;
    }
    // Keep the latest command per device so gameplay bursts produce bounded native work.
    for message in requests {
        let (target, request) = match message.normalized() {
            GamepadRumble::Pulse {
                gamepad,
                strong,
                weak,
                duration,
            } if !duration.is_zero() && (strong > 0.0 || weak > 0.0) => (
                gamepad,
                Request::Play(Pulse {
                    strong,
                    weak,
                    duration,
                }),
            ),
            GamepadRumble::Pulse { gamepad, .. } | GamepadRumble::Stop { gamepad } => {
                (gamepad, Request::Stop)
            }
        };
        if let Some(id) = target {
            if let Some(entry) = targets.iter_mut().find(|entry| entry.0 == id) {
                entry.1 = Some(request);
            }
        } else {
            for entry in &mut *targets {
                entry.1 = Some(request);
            }
        }
    }
    pending.into_iter().take(count).map(|(_, request)| request)
}

#[derive(Default)]
struct RumbleFocus {
    blocked: BTreeSet<InputWindowId>,
    lost_this_frame: BTreeSet<InputWindowId>,
}

impl RumbleFocus {
    fn observe(&mut self, edges: &[InputEdge]) {
        self.lost_this_frame.clear();
        for edge in edges {
            match edge.kind {
                InputEdgeKind::Window(InputWindowEvent::Focused(true)) => {
                    self.blocked.remove(&edge.window);
                }
                InputEdgeKind::Window(
                    InputWindowEvent::Focused(false)
                    | InputWindowEvent::CloseRequested
                    | InputWindowEvent::SurfaceRetired,
                ) => {
                    self.blocked.insert(edge.window);
                    self.lost_this_frame.insert(edge.window);
                }
                _ => (),
            }
        }
    }

    fn permits(&self, window: InputWindowId) -> bool {
        !self.blocked.contains(&window) && !self.lost_this_frame.contains(&window)
    }
}

#[derive(Default)]
pub(super) struct NativeRumble {
    // Gilrs assigns monotonically increasing effect IDs to a dense VecMap. Recycle two handles
    // per device slot across pulses and reconnects to keep its effect storage bounded.
    slots: Vec<RumbleSlot>,
    focus: RumbleFocus,
    warned: bool,
    disabled: bool,
}

impl NativeRumble {
    fn play(&mut self, gilrs: &mut Gilrs, device: &GamepadDevice, pulse: Pulse) {
        if self.disabled {
            return;
        }
        if let Err(error) = self.try_play(gilrs, device, pulse) {
            if !std::mem::replace(&mut self.warned, true) {
                warn(format_args!("gamepad rumble could not start: {error}"));
            }
            if error == ff::Error::SendFailed {
                self.disabled = true;
                self.stop_all();
            }
        }
    }

    fn try_play(
        &mut self,
        gilrs: &mut Gilrs,
        device: &GamepadDevice,
        pulse: Pulse,
    ) -> Result<(), ff::Error> {
        let target = Some(device.id());
        let index = self
            .slots
            .iter()
            .position(|slot| slot.target == target)
            .or_else(|| self.slots.iter().position(|slot| slot.target.is_none()));
        let index = match index {
            Some(index) => index,
            None if self.slots.len() == MAX_DEVICES => return Err(ff::Error::Other),
            None => {
                let index = self.slots.len();
                self.slots.push(RumbleSlot::new(gilrs)?);
                index
            }
        };
        let slot = &mut self.slots[index];
        if slot.target != target {
            slot.strong.set_gamepads(&[device.native], gilrs)?;
            slot.weak.set_gamepads(&[device.native], gilrs)?;
            slot.target = target;
        }
        let result = slot.play(pulse);
        if result.is_err() {
            slot.stop();
        }
        result
    }

    pub(super) fn stop(&mut self, gamepad: u64) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.target == Some(gamepad))
        {
            slot.stop();
        }
    }

    fn stop_all(&mut self) {
        for slot in &mut self.slots {
            slot.stop();
        }
    }

    /// Returns whether the feedback worker needs time to apply queued stops.
    pub(super) fn close(&mut self) -> bool {
        if self.slots.is_empty() {
            return false;
        }
        self.stop_all();
        self.slots.clear();
        !self.disabled
    }
}

struct RumbleSlot {
    target: Option<u64>,
    strong: ff::Effect,
    weak: ff::Effect,
}

impl RumbleSlot {
    fn new(gilrs: &mut Gilrs) -> Result<Self, ff::Error> {
        Ok(Self {
            target: None,
            // Scaling a unit magnitude by the requested u16 output preserves low strengths
            // despite Gilrs's cutoff for gains below 0.05.
            strong: motor_effect(gilrs, ff::BaseEffectType::Strong { magnitude: 1 })?,
            weak: motor_effect(gilrs, ff::BaseEffectType::Weak { magnitude: 1 })?,
        })
    }

    fn play(&self, pulse: Pulse) -> Result<(), ff::Error> {
        let repeat = finite_repeat(pulse.duration);
        for (effect, strength) in [(&self.strong, pulse.strong), (&self.weak, pulse.weak)] {
            effect.set_gain((strength * f32::from(u16::MAX)).round())?;
            effect.set_repeat(repeat)?;
        }
        self.strong.play()?;
        self.weak.play()
    }

    fn stop(&mut self) {
        if self.target.take().is_some() {
            let _ = self.strong.stop();
            let _ = self.weak.stop();
        }
    }
}

fn motor_effect(gilrs: &mut Gilrs, kind: ff::BaseEffectType) -> Result<ff::Effect, ff::Error> {
    ff::EffectBuilder::new()
        .add_effect(ff::BaseEffect {
            kind,
            ..Default::default()
        })
        .finish(gilrs)
}

fn finite_repeat(duration: Duration) -> ff::Repeat {
    // The pinned worker emits the one-tick base effect at tick zero and once more on the tick
    // when it transitions to stopped. Account for those two ticks in the pulse budget.
    let repeat = duration.saturating_sub(Duration::from_millis(100));
    ff::Repeat::For(ff::Ticks::from(repeat))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InputSeatId, MAX_GAMEPAD_RUMBLE_DURATION};

    #[test]
    fn rumble_uses_the_latest_command_for_each_connected_target() {
        let pulse = |gamepad, duration| GamepadRumble::Pulse {
            gamepad,
            strong: 0.5,
            weak: 1.5,
            duration,
        };
        let requests = [
            pulse(None, MAX_GAMEPAD_RUMBLE_DURATION),
            GamepadRumble::Stop { gamepad: Some(2) },
            pulse(Some(3), Duration::ZERO),
            pulse(Some(9), Duration::from_millis(10)),
        ];
        assert!(
            pending_requests([1, 2, 3].into_iter(), requests.into_iter()).eq([
                Some(Request::Play(Pulse {
                    strong: 0.5,
                    weak: 1.0,
                    duration: MAX_GAMEPAD_RUMBLE_DURATION,
                })),
                Some(Request::Stop),
                Some(Request::Stop),
            ])
        );

        let requests = [requests[0], GamepadRumble::Stop { gamepad: None }];
        assert!(
            pending_requests([1, 2, 3].into_iter(), requests.into_iter())
                .eq([Some(Request::Stop); 3])
        );
    }

    #[test]
    fn rumble_stays_suppressed_after_window_loss_until_a_fresh_focused_frame() {
        let window = InputWindowId::PRIMARY;
        let other = InputWindowId::new(2);
        let edge =
            |event| InputEdge::new(window, InputSeatId::PRIMARY, InputEdgeKind::Window(event));
        let mut focus = RumbleFocus::default();
        assert!(focus.permits(window));
        focus.observe(&[edge(InputWindowEvent::Focused(false))]);
        assert!(!focus.permits(window));
        assert!(focus.permits(other));
        focus.observe(&[]);
        assert!(!focus.permits(window));
        focus.observe(&[
            edge(InputWindowEvent::CloseRequested),
            edge(InputWindowEvent::Focused(true)),
        ]);
        assert!(!focus.permits(window));
        focus.observe(&[]);
        assert!(focus.permits(window));
        focus.observe(&[edge(InputWindowEvent::SurfaceRetired)]);
        focus.observe(&[]);
        assert!(!focus.permits(window));
    }

    #[test]
    fn native_rumble_quantizes_pulses_to_a_finite_repeat() {
        assert_eq!(
            finite_repeat(Duration::from_nanos(1)),
            ff::Repeat::For(ff::Ticks::from_ms(0))
        );
        assert_eq!(
            finite_repeat(MAX_GAMEPAD_RUMBLE_DURATION),
            ff::Repeat::For(ff::Ticks::from_ms(1900)),
        );
    }
}

use std::time::Duration;

use ::gilrs::{Gilrs, ff};

use super::super::{GamepadDevice, MAX_DEVICES, rumble::Pulse, warn};

// Gilrs 0.11.2 drives force feedback on a 50 ms tick and does not acknowledge Stop.
pub(super) const FF_CLOSE_GRACE: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(super) struct NativeRumble {
    // Gilrs assigns monotonically increasing effect IDs to a dense VecMap. Recycle two handles
    // per device slot across pulses and reconnects to keep its effect storage bounded.
    slots: Vec<RumbleSlot>,
    warned: bool,
    disabled: bool,
}

impl NativeRumble {
    pub(super) fn play(&mut self, gilrs: &mut Gilrs, device: &GamepadDevice, pulse: Pulse) {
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

    pub(super) fn stop_all(&mut self) {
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
    use crate::MAX_GAMEPAD_RUMBLE_DURATION;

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

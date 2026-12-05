use std::{
    sync::{Arc, Mutex, TryLockError},
    time::Duration,
};

use kira::{Frame, effect::Effect, info::Info};

use super::{AudioBusId, PeakMeter};

/// Reduces a bus's gain while another bus's rendered peak exceeds `threshold`.
#[derive(Clone, Debug, PartialEq)]
pub struct BusDucking {
    pub trigger: AudioBusId,
    /// Linear peak amplitude. Values above one are useful before final output clipping.
    pub threshold: f32,
    /// Linear gain applied in addition to the target bus's own gain, in `0.0..=1.0`.
    pub duck_gain: f32,
    pub attack: Duration,
    pub release: Duration,
}

impl Default for BusDucking {
    fn default() -> Self {
        Self {
            trigger: AudioBusId::VOICE,
            threshold: 0.05,
            duck_gain: 0.35,
            attack: Duration::from_millis(80),
            release: Duration::from_millis(250),
        }
    }
}

pub(super) struct DuckingInput {
    pub(super) meter: PeakMeter,
    pub(super) threshold: f32,
    pub(super) duck_gain: f32,
    pub(super) attack: Duration,
    pub(super) release: Duration,
}

#[derive(Clone, Default)]
pub(super) struct DuckingControl(Arc<Mutex<DuckingCommand>>);

#[derive(Default)]
enum DuckingCommand {
    #[default]
    Unchanged,
    Set(Option<DuckingInput>),
}

impl DuckingControl {
    pub(super) fn set(&self, input: Option<DuckingInput>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = DuckingCommand::Set(input);
    }
}

pub(super) struct DuckingEffect {
    control: DuckingControl,
    input: Option<DuckingInput>,
    gain: f32,
    target: f32,
    remaining: f64,
}

impl DuckingEffect {
    pub(super) fn new(control: DuckingControl) -> Self {
        Self {
            control,
            input: None,
            gain: 1.0,
            target: 1.0,
            remaining: 0.0,
        }
    }
}

impl Effect for DuckingEffect {
    fn on_start_processing(&mut self) {
        let command = match self.control.0.try_lock() {
            Ok(mut command) => std::mem::take(&mut *command),
            Err(TryLockError::Poisoned(error)) => std::mem::take(&mut *error.into_inner()),
            Err(TryLockError::WouldBlock) => return,
        };
        if let DuckingCommand::Set(input) = command {
            self.input = input;
        }
    }

    fn process(&mut self, frames: &mut [Frame], dt: f64, _: &Info) {
        let (target, duration) = self.input.as_ref().map_or((1.0, Duration::ZERO), |input| {
            let meter = input.meter.read();
            if meter.peak_left.max(meter.peak_right) > input.threshold {
                (input.duck_gain, input.attack)
            } else {
                (1.0, input.release)
            }
        });
        if target != self.target {
            self.target = target;
            self.remaining = duration.as_secs_f64();
        }
        if self.gain == 1.0 && self.target == 1.0 {
            return;
        }
        for frame in frames {
            if self.remaining <= dt {
                self.gain = self.target;
            } else {
                self.gain += (self.target - self.gain) * (dt / self.remaining) as f32;
            }
            self.remaining = (self.remaining - dt).max(0.0);
            *frame *= self.gain;
        }
    }
}

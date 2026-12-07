use std::time::Duration;

use kira::{
    Decibels, Frame, Parameter, Tween,
    command::{CommandReader, CommandWriter, ValueChangeCommand, command_writer_and_reader},
    effect::Effect,
    info::Info,
};

use crate::{
    dsp::set_parameter,
    handoff::{AudioReceiver, AudioSender, handoff},
};

use super::{AudioBusId, PeakMeter, sends::SendTap};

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

pub(super) struct BusFaderControl {
    volume: CommandWriter<ValueChangeCommand<Decibels>>,
    ducking: AudioSender<Option<DuckingInput>>,
}

impl BusFaderControl {
    pub(super) fn set_volume(&mut self, volume: Decibels, tween: Tween) {
        self.volume.write(ValueChangeCommand {
            target: volume.into(),
            tween,
        });
    }

    pub(super) fn set_ducking(&mut self, input: Option<DuckingInput>) {
        self.ducking.publish(Box::new(input));
    }

    pub(super) fn reap(&self) {
        self.ducking.reap();
    }
}

pub(super) struct BusFader {
    volume: Parameter<Decibels>,
    read_volume: CommandReader<ValueChangeCommand<Decibels>>,
    ducking: AudioReceiver<Option<DuckingInput>>,
    input: Option<Box<Option<DuckingInput>>>,
    gain: f32,
    target: f32,
    remaining: f64,
    send_tap: Option<SendTap>,
}

impl BusFader {
    pub(super) fn build(send_tap: Option<SendTap>) -> (Box<dyn Effect>, BusFaderControl) {
        let (volume, read_volume) = command_writer_and_reader();
        let (control, ducking) = handoff();
        let fader = Self {
            volume: Parameter::new(Decibels::IDENTITY.into(), Decibels::IDENTITY),
            read_volume,
            ducking,
            input: None,
            gain: 1.0,
            target: 1.0,
            remaining: 0.0,
            send_tap,
        };
        (
            Box::new(fader),
            BusFaderControl {
                volume,
                ducking: control,
            },
        )
    }
}

impl Effect for BusFader {
    fn on_start_processing(&mut self) {
        if let Some(command) = self.read_volume.read() {
            set_parameter(&mut self.volume, command.target, command.tween);
        }
        self.ducking.update(&mut self.input, |_| true, |_| true);
        if let Some(tap) = &mut self.send_tap {
            tap.read_commands();
        }
    }

    fn process(&mut self, frames: &mut [Frame], dt: f64, info: &Info) {
        let (target, duration) =
            self.input
                .as_deref()
                .and_then(Option::as_ref)
                .map_or((1.0, Duration::ZERO), |input| {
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
        let len = frames.len() as f64;
        self.volume.update(dt * len, info);
        for (index, frame) in frames.iter_mut().enumerate() {
            if self.remaining > dt {
                self.gain += (self.target - self.gain) * (dt / self.remaining) as f32;
                self.remaining -= dt;
            } else {
                self.gain = self.target;
                self.remaining = 0.0;
            }
            let fader = self
                .volume
                .interpolated_value((index + 1) as f64 / len)
                .as_amplitude();
            let gain = fader * self.gain;
            *frame *= gain;
            if let Some(tap) = &self.send_tap {
                tap.write(index, gain, *frame);
            }
        }
        if let Some(tap) = &mut self.send_tap {
            tap.publish(dt * len, info);
        }
    }
}

use crate::backend::BLOCK_FRAMES;
use std::time::Duration;

use kira::{
    Decibels, Frame, Parameter, Tween,
    command::{CommandReader, CommandWriter, ValueChangeCommand, command_writer_and_reader},
    effect::Effect,
    info::Info,
};

use super::{AudioBusId, sends::SendTap};
use crate::dsp::set_parameter;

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

pub(super) struct BusFaderControl {
    volume: CommandWriter<ValueChangeCommand<Decibels>>,
}

impl BusFaderControl {
    pub(super) fn set_volume(&mut self, volume: Decibels, tween: Tween) {
        self.volume.write(ValueChangeCommand {
            target: volume.into(),
            tween,
        });
    }
}

pub(super) struct BusFader {
    pub(super) gains: [f32; BLOCK_FRAMES],
    volume: Parameter<Decibels>,
    read_volume: CommandReader<ValueChangeCommand<Decibels>>,
    pub(super) send_tap: Option<SendTap>,
}

impl BusFader {
    pub(super) fn build() -> (Self, BusFaderControl) {
        let (volume, read_volume) = command_writer_and_reader();
        let fader = Self {
            gains: [1.; BLOCK_FRAMES],
            volume: Parameter::new(Decibels::IDENTITY.into(), Decibels::IDENTITY),
            read_volume,
            send_tap: None,
        };
        (fader, BusFaderControl { volume })
    }

    /// The insert output already includes ducking. Descendants and spatial sends
    /// inherit the combined gain. Only the current plan publishes to shared returns.
    pub(super) fn apply(
        &mut self,
        frames: &mut [Frame],
        dt: f64,
        info: &Info,
        duck: &[f32; BLOCK_FRAMES],
        current: bool,
    ) {
        let len = frames.len() as f64;
        self.volume.update(dt * len, info);
        for (index, frame) in frames.iter_mut().enumerate() {
            let gain = self
                .volume
                .interpolated_value((index + 1) as f64 / len)
                .as_amplitude();
            self.gains[index] = gain * duck[index];
            *frame *= gain;
        }
        if current && let Some(tap) = &mut self.send_tap {
            tap.publish(frames, &self.gains, dt * len, info);
        }
    }
}

impl Effect for BusFader {
    fn on_start_processing(&mut self) {
        if let Some(command) = self.read_volume.read() {
            set_parameter(&mut self.volume, command.target, command.tween);
        }
        if let Some(tap) = &mut self.send_tap {
            tap.read_commands();
        }
    }

    fn process(&mut self, frames: &mut [Frame], dt: f64, info: &Info) {
        self.apply(frames, dt, info, &[1.; BLOCK_FRAMES], true);
    }
}

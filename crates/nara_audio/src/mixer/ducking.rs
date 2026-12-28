use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
type GainBlock = Arc<[AtomicU32; crate::backend::BLOCK_FRAMES]>;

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
    pub(super) gains: GainBlock,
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
    gains: GainBlock,
    volume: Parameter<Decibels>,
    read_volume: CommandReader<ValueChangeCommand<Decibels>>,
    send_tap: Option<SendTap>,
}

impl BusFader {
    pub(super) fn build(send_tap: Option<SendTap>) -> (Box<dyn Effect>, BusFaderControl) {
        let (volume, read_volume) = command_writer_and_reader();
        let gains: GainBlock = Arc::new(std::array::from_fn(|_| AtomicU32::new(1f32.to_bits())));
        let fader = Self {
            gains: gains.clone(),
            volume: Parameter::new(Decibels::IDENTITY.into(), Decibels::IDENTITY),
            read_volume,
            send_tap,
        };
        (Box::new(fader), BusFaderControl { gains, volume })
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
        let len = frames.len() as f64;
        self.volume.update(dt * len, info);
        for (index, frame) in frames.iter_mut().enumerate() {
            let gain = self
                .volume
                .interpolated_value((index + 1) as f64 / len)
                .as_amplitude();
            self.gains[index].store(gain.to_bits(), Ordering::Relaxed);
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

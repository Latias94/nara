use std::f64::consts::PI;

use kira::{
    Frame, Parameter, Tween,
    command::ValueChangeCommand,
    effect::{Effect, EffectBuilder},
    info::Info,
};

use super::{FilterMode, safe_frequency, sanitize_frame};

kira::command_writers_and_readers! {
    mode: FilterMode,
    cutoff: ValueChangeCommand<f64>,
    resonance: ValueChangeCommand<f64>,
    mix: ValueChangeCommand<f64>,
}

pub(crate) struct FilterBuilder {
    pub(crate) mode: FilterMode,
    pub(crate) cutoff: f64,
    pub(crate) resonance: f64,
    pub(crate) mix: f32,
}

pub(crate) struct FilterHandle(CommandWriters);

impl FilterHandle {
    pub(crate) fn set_mode(&mut self, mode: FilterMode) {
        self.0.mode.write(mode);
    }

    pub(crate) fn set_cutoff(&mut self, hz: f64, tween: Tween) {
        self.0.cutoff.write(ValueChangeCommand {
            target: hz.into(),
            tween,
        });
    }

    pub(crate) fn set_resonance(&mut self, resonance: f64, tween: Tween) {
        self.0.resonance.write(ValueChangeCommand {
            target: resonance.into(),
            tween,
        });
    }

    pub(crate) fn set_mix(&mut self, mix: f32, tween: Tween) {
        self.0.mix.write(ValueChangeCommand {
            target: f64::from(mix).into(),
            tween,
        });
    }
}

impl EffectBuilder for FilterBuilder {
    type Handle = FilterHandle;

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        let (writer, commands) = command_writers_and_readers();
        (
            Box::new(Filter {
                commands,
                mode: self.mode,
                cutoff: Parameter::new(self.cutoff.into(), self.cutoff),
                resonance: Parameter::new(self.resonance.into(), self.resonance),
                mix: Parameter::new(f64::from(self.mix).into(), f64::from(self.mix)),
                integrator_one: Frame::ZERO,
                integrator_two: Frame::ZERO,
            }),
            FilterHandle(writer),
        )
    }
}

struct Filter {
    commands: CommandReaders,
    mode: FilterMode,
    cutoff: Parameter,
    resonance: Parameter,
    mix: Parameter,
    integrator_one: Frame,
    integrator_two: Frame,
}

impl Effect for Filter {
    fn on_start_processing(&mut self) {
        if let Some(mode) = self.commands.mode.read() {
            self.mode = mode;
        }
        self.cutoff.read_command(&mut self.commands.cutoff);
        self.resonance.read_command(&mut self.commands.resonance);
        self.mix.read_command(&mut self.commands.mix);
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, info: &Info) {
        let len = input.len() as f64;
        self.cutoff.update(dt * len, info);
        self.resonance.update(dt * len, info);
        self.mix.update(dt * len, info);

        // The same topology-preserving state-variable filter used by Kira, with the
        // frequency capped before computing the tangent, including during live sweeps.
        let sample_rate = 1.0 / dt;
        for (index, frame) in input.iter_mut().enumerate() {
            let t = (index + 1) as f64 / len;
            let hz = safe_frequency(self.cutoff.interpolated_value(t), sample_rate);
            let g = (PI * (hz * dt).max(0.0001)).tan();
            let k = 2.0 - 1.9 * self.resonance.interpolated_value(t);
            let a1 = 1.0 / (1.0 + g * (g + k));
            let a2 = g * a1;
            let a3 = g * a2;
            let dry = sanitize_frame(*frame);
            let high = dry - self.integrator_two;
            let band = self.integrator_one * a1 as f32 + high * a2 as f32;
            let low = self.integrator_two + self.integrator_one * a2 as f32 + high * a3 as f32;
            self.integrator_one = sanitize_frame(band * 2.0 - self.integrator_one);
            self.integrator_two = sanitize_frame(low * 2.0 - self.integrator_two);
            let wet = match self.mode {
                FilterMode::LowPass => low,
                FilterMode::BandPass => band,
                FilterMode::HighPass => dry - band * k as f32 - low,
            };
            let mix = self.mix.interpolated_value(t) as f32;
            *frame = sanitize_frame(wet * mix.sqrt() + dry * (1.0 - mix).sqrt());
        }
    }
}

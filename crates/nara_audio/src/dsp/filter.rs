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

impl FilterBuilder {
    pub(crate) fn build_occlusion(self) -> (Box<dyn Effect>, FilterHandle) {
        let (effect, handle) = self.build_filter::<true>();
        (Box::new(effect), handle)
    }

    fn build_filter<const OCCLUSION: bool>(self) -> (Filter<OCCLUSION>, FilterHandle) {
        let (writer, commands) = command_writers_and_readers();
        (
            Filter {
                commands,
                mode: self.mode,
                cutoff: Parameter::new(self.cutoff.into(), self.cutoff),
                resonance: Parameter::new(self.resonance.into(), self.resonance),
                mix: Parameter::new(f64::from(self.mix).into(), f64::from(self.mix)),
                integrator_one: Frame::ZERO,
                integrator_two: Frame::ZERO,
            },
            FilterHandle(writer),
        )
    }
}

impl EffectBuilder for FilterBuilder {
    type Handle = FilterHandle;

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        let (effect, handle) = self.build_filter::<false>();
        (Box::new(effect), handle)
    }
}

struct Filter<const OCCLUSION: bool> {
    commands: CommandReaders,
    mode: FilterMode,
    cutoff: Parameter,
    resonance: Parameter,
    mix: Parameter,
    integrator_one: Frame,
    integrator_two: Frame,
}

impl<const OCCLUSION: bool> Effect for Filter<OCCLUSION> {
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
        self.mix.update(dt * len, info);
        if OCCLUSION && self.mix.previous_value() == 0.0 && self.mix.value() == 0.0 {
            return;
        }
        self.cutoff.update(dt * len, info);
        self.resonance.update(dt * len, info);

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
            self.integrator_one =
                super::flush_frame(sanitize_frame(band * 2.0 - self.integrator_one));
            self.integrator_two =
                super::flush_frame(sanitize_frame(low * 2.0 - self.integrator_two));
            let wet = match self.mode {
                FilterMode::LowPass => low,
                FilterMode::BandPass => band,
                FilterMode::HighPass => dry - band * k as f32 - low,
            };
            let mix = self.mix.interpolated_value(t).clamp(0.0, 1.0) as f32;
            *frame = sanitize_frame(if OCCLUSION {
                // The bypass and low-pass outputs are correlated, especially below cutoff.
                wet * mix + dry * (1.0 - mix)
            } else {
                wet * mix.sqrt() + dry * (1.0 - mix).sqrt()
            });
        }
        if OCCLUSION && self.mix.value() == 0.0 {
            // Drop history from before the bypass interval so the next fade starts fresh.
            self.integrator_one = Frame::ZERO;
            self.integrator_two = Frame::ZERO;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kira::info::MockInfoBuilder;

    use super::*;

    #[test]
    fn negative_mix_is_dry_and_tiny_feedback_is_flushed() {
        let (mut filter, _) = FilterBuilder {
            mode: FilterMode::LowPass,
            cutoff: 1000.,
            resonance: 0.,
            mix: -0.1,
        }
        .build_filter::<false>();
        let info = MockInfoBuilder::new().build();
        let mut frame = [Frame::new(0.5, 1e-30)];
        filter.process(&mut frame, 1. / 48000., &info);
        assert_eq!(frame[0].left, 0.5);
        assert_eq!(filter.integrator_one.right, 0.);
        assert_eq!(filter.integrator_two.right, 0.);
    }

    #[test]
    fn occlusion_filter_disengages_after_fading_and_reuses_its_handle() {
        let (mut effect, mut handle) = FilterBuilder {
            mode: FilterMode::LowPass,
            cutoff: 1_000.0,
            resonance: 0.0,
            mix: 1.0,
        }
        .build_filter::<true>();
        let info = MockInfoBuilder::new().build();
        let dt = 1.0 / 48_000.0;
        let fade = Tween {
            duration: Duration::from_millis(2),
            ..Default::default()
        };
        let dry = Frame::from_mono(0.5);

        effect.process(&mut [dry; 48], dt, &info);
        handle.set_mix(0.0, fade);
        effect.on_start_processing();
        effect.process(&mut [dry; 48], dt, &info);
        assert!(effect.mix.value() > 0.0 && effect.mix.value() < 1.0);
        assert_ne!(effect.integrator_two, Frame::ZERO);

        effect.process(&mut [dry; 48], dt, &info);
        let mut block = [Frame::from_mono(-0.5); 48];
        let clear = block;
        effect.process(&mut block, dt, &info);
        assert_eq!(effect.mix.value(), 0.0);
        assert_eq!(block, clear);
        assert_eq!(effect.integrator_one, Frame::ZERO);
        assert_eq!(effect.integrator_two, Frame::ZERO);

        handle.set_mix(1.0, fade);
        effect.on_start_processing();
        effect.process(&mut block, dt, &info);
        assert_ne!(block, clear);
        assert_ne!(effect.integrator_two, Frame::ZERO);
    }
}

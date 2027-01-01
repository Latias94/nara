use std::f64::consts::TAU;

use kira::{
    Frame, Parameter, Tween,
    command::{CommandReader, CommandWriter, ValueChangeCommand, command_writer_and_reader},
    effect::{Effect, EffectBuilder},
    info::Info,
};

use super::{safe_frequency, sanitize_frame, set_parameter};

pub(super) const MAX_DELAY_SECONDS: f32 = 2.0;
const TAP_FADE_FRAMES: usize = 128;

/// Retarget a delay without jumping between distant samples. Finish any in-flight fade before
/// starting another, so even rapid edits never interrupt the current blend.
pub(super) struct DelayTap {
    current: usize,
    previous: usize,
    remaining: usize,
}

impl DelayTap {
    pub(super) fn new(frames: usize) -> Self {
        Self {
            current: frames,
            previous: frames,
            remaining: 0,
        }
    }

    pub(super) fn longest_active_delay(&self) -> usize {
        if self.remaining == 0 {
            self.current
        } else {
            self.current.max(self.previous)
        }
    }

    pub(super) fn read(&mut self, target: Option<usize>, sample: impl Fn(usize) -> Frame) -> Frame {
        if let Some(target) = target
            && self.remaining == 0
            && self.current != target
        {
            self.previous = self.current;
            self.current = target;
            self.remaining = TAP_FADE_FRAMES;
        }
        if self.remaining == 0 {
            return sample(self.current);
        }
        self.remaining -= 1;
        let old_weight = self.remaining as f32 / TAP_FADE_FRAMES as f32;
        sample(self.previous) * old_weight + sample(self.current) * (1.0 - old_weight)
    }
}

fn capacity(sample_rate: u32) -> usize {
    (sample_rate as usize)
        .saturating_mul(MAX_DELAY_SECONDS as usize)
        .max(1)
}

pub(super) fn memory_bytes(sample_rate: u32) -> usize {
    capacity(sample_rate).saturating_mul(size_of::<Frame>())
}

#[derive(Clone, Copy)]
pub(super) struct DelaySettings {
    pub(super) seconds: f32,
    pub(super) feedback: f32,
    pub(super) damping_hz: Option<f32>,
}

pub(super) struct RingDelayBuilder(pub(super) DelaySettings, pub(super) f32);

pub(super) struct RingDelayHandle {
    settings: CommandWriter<(DelaySettings, Tween)>,
    mix: CommandWriter<ValueChangeCommand<f64>>,
}

impl RingDelayHandle {
    pub(super) fn configure(&mut self, settings: DelaySettings, tween: Tween) {
        self.settings.write((settings, tween));
    }

    pub(super) fn set_mix(&mut self, mix: f32, tween: Tween) {
        self.mix.write(ValueChangeCommand {
            target: f64::from(mix).into(),
            tween,
        });
    }
}

struct RingDelay {
    settings: CommandReader<(DelaySettings, Tween)>,
    mix_command: CommandReader<ValueChangeCommand<f64>>,
    mix: Parameter,
    feedback: Parameter,
    cutoff: Parameter,
    damping: Parameter,
    damped_tap: Frame,
    seconds: f32,
    sample_rate: u32,
    delay_frames: usize,
    tap: DelayTap,
    buffer: Box<[Frame]>,
    cursor: usize,
}

impl EffectBuilder for RingDelayBuilder {
    type Handle = RingDelayHandle;

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        let (settings, settings_reader) = command_writer_and_reader();
        let (mix, mix_reader) = command_writer_and_reader();
        let damping = f64::from(self.0.damping_hz.is_some());
        let cutoff = f64::from(self.0.damping_hz.unwrap_or(20_000.0));
        let feedback = f64::from(self.0.feedback);
        let wet = f64::from(self.1);
        let effect = RingDelay {
            settings: settings_reader,
            mix_command: mix_reader,
            mix: Parameter::new(wet.into(), wet),
            feedback: Parameter::new(feedback.into(), feedback),
            cutoff: Parameter::new(cutoff.into(), cutoff),
            damping: Parameter::new(damping.into(), damping),
            damped_tap: Frame::ZERO,
            seconds: self.0.seconds,
            sample_rate: 1,
            delay_frames: 1,
            tap: DelayTap::new(1),
            buffer: Box::default(),
            cursor: 0,
        };
        (Box::new(effect), RingDelayHandle { settings, mix })
    }
}

impl RingDelay {
    fn update_delay_frames(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        self.delay_frames = ((f64::from(self.seconds) * f64::from(self.sample_rate)).round()
            as usize)
            .clamp(1, self.buffer.len());
    }
}

impl Effect for RingDelay {
    fn init(&mut self, sample_rate: u32, _: usize) {
        // Reserve the full range so a live delay-time change can keep the recorded history.
        self.buffer = vec![Frame::ZERO; capacity(sample_rate)].into_boxed_slice();
        self.cursor = 0;
        self.damped_tap = Frame::ZERO;
        self.sample_rate = sample_rate;
        self.update_delay_frames();
        self.tap = DelayTap::new(self.delay_frames);
    }

    fn on_change_sample_rate(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate;
        self.update_delay_frames();
    }

    fn on_start_processing(&mut self) {
        if let Some(command) = self.mix_command.read() {
            set_parameter(&mut self.mix, command.target, command.tween);
        }
        if let Some((settings, tween)) = self.settings.read() {
            self.seconds = settings.seconds;
            self.update_delay_frames();
            set_parameter(
                &mut self.feedback,
                f64::from(settings.feedback).into(),
                tween,
            );
            set_parameter(
                &mut self.damping,
                f64::from(settings.damping_hz.is_some()).into(),
                tween,
            );
            if let Some(hz) = settings.damping_hz {
                set_parameter(&mut self.cutoff, f64::from(hz).into(), tween);
            }
        }
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, info: &Info) {
        if self.buffer.is_empty() {
            return;
        }
        let len = input.len() as f64;
        self.mix.update(dt * len, info);
        self.feedback.update(dt * len, info);
        self.damping.update(dt * len, info);
        self.cutoff.update(dt * len, info);
        let cutoff = safe_frequency(self.cutoff.value(), f64::from(self.sample_rate));
        let damping_step = -(-TAU * cutoff * dt).exp_m1() as f32;
        let capacity = self.buffer.len();
        for (index, frame) in input.iter_mut().enumerate() {
            let cursor = self.cursor;
            let delayed = self.tap.read(Some(self.delay_frames), |delay| {
                let tap = if cursor >= delay {
                    cursor - delay
                } else {
                    cursor + capacity - delay
                };
                self.buffer[tap]
            });
            let t = (index + 1) as f64 / len;
            let damping = self.damping.interpolated_value(t) as f32;
            let feedback = self.feedback.interpolated_value(t) as f32;
            let mix = self.mix.interpolated_value(t).clamp(0.0, 1.0) as f32;
            let dry = sanitize_frame(*frame);
            self.damped_tap =
                super::flush_frame(self.damped_tap + (delayed - self.damped_tap) * damping_step);
            let feedback_tap = delayed * (1.0 - damping) + self.damped_tap * damping;
            self.buffer[cursor] = super::flush_frame(sanitize_frame(dry + feedback_tap * feedback));
            self.cursor = if cursor + 1 == capacity {
                0
            } else {
                cursor + 1
            };
            *frame = sanitize_frame(delayed * mix.sqrt() + dry * (1.0 - mix).sqrt());
        }
    }
}

#[cfg(test)]
mod tests {
    use kira::info::MockInfoBuilder;

    use super::*;

    #[test]
    fn queued_settings_before_init_and_new_rate_use_the_correct_tap() {
        let mut settings = DelaySettings {
            seconds: 0.1,
            feedback: 0.,
            damping_hz: None,
        };
        let (mut delay, mut control) = RingDelayBuilder(settings, 1.1).build();
        settings.seconds = 0.002;
        control.configure(settings, Tween::default());
        delay.on_start_processing();
        delay.init(48_000, 128);
        let info = MockInfoBuilder::new().build();
        for (rate, expected) in [(48_000, 96), (24_000, 48)] {
            delay.on_change_sample_rate(rate);
            let dt = 1.0 / f64::from(rate);
            delay.process(&mut [Frame::ZERO; 128], dt, &info);
            let mut frames = [Frame::ZERO; 128];
            frames[0] = Frame::from_mono(0.5);
            delay.process(&mut frames, dt, &info);
            assert_eq!(frames[expected], Frame::from_mono(0.5));
        }
    }

    #[test]
    fn zero_feedback_produces_one_unfiltered_echo_at_the_exact_delay() {
        let (mut delay, _) = RingDelayBuilder(
            DelaySettings {
                seconds: 0.002,
                feedback: 0.0,
                damping_hz: Some(300.0),
            },
            1.0,
        )
        .build();
        let rate = 48_000;
        delay.init(rate, 128);
        let impulse = Frame::new(0.5, -0.25);
        let mut frames = [Frame::ZERO; 400];
        frames[0] = impulse;
        let info = MockInfoBuilder::new().build();
        for block in frames.chunks_mut(31) {
            delay.on_start_processing();
            delay.process(block, 1.0 / f64::from(rate), &info);
        }
        assert_eq!(frames[96], impulse);
        frames[96] = Frame::ZERO;
        assert_eq!(frames, [Frame::ZERO; 400]);
    }
}

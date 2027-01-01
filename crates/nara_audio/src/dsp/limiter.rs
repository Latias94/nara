use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use kira::{
    Frame, Parameter, Tween, Value,
    command::{CommandReader, CommandWriter, command_writer_and_reader},
    effect::{Effect, EffectBuilder},
    info::Info,
};

use super::{DspParameterError, delay::DelayTap, finite_range, sanitize_frame, set_parameter};
use crate::mixer::tween;

const MAX_LOOKAHEAD_MS: f32 = 20.0;
// Holds the full 20 ms window through 192 kHz. Higher rates shorten the effective window.
const MAX_LOOKAHEAD_FRAMES: usize = 3_840;

/// Settings for a stereo-linked sample-peak limiter. Installed limiters keep the same
/// lookahead latency when bypassed so their dry and limited signals stay aligned.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(default, deny_unknown_fields))]
pub struct LookaheadLimiterSettings {
    /// Sample-peak ceiling in dBFS, in `-24.0..=0.0`.
    pub ceiling_db: f32,
    /// Delay in milliseconds, in `0.5..=20.0`.
    pub lookahead_ms: f32,
    /// Gain attack in milliseconds, in `0.1..=50.0`, capped by the effective delay.
    pub attack_ms: f32,
    /// Gain release time constant in milliseconds, in `5.0..=1000.0`.
    pub release_ms: f32,
    pub enabled: bool,
}

impl Default for LookaheadLimiterSettings {
    fn default() -> Self {
        Self {
            ceiling_db: -0.3,
            lookahead_ms: 5.0,
            attack_ms: 2.0,
            release_ms: 60.0,
            enabled: true,
        }
    }
}

impl LookaheadLimiterSettings {
    pub fn validate(&self) -> Result<(), DspParameterError> {
        finite_range("ceiling_db", self.ceiling_db, -24.0..=0.0)?;
        finite_range("lookahead_ms", self.lookahead_ms, 0.5..=MAX_LOOKAHEAD_MS)?;
        finite_range("attack_ms", self.attack_ms, 0.1..=50.0)?;
        finite_range("release_ms", self.release_ms, 5.0..=1000.0)
    }
}

/// Controls an installed limiter and reads its most recent block's peak gain reduction.
pub struct LookaheadLimiterHandle {
    settings: Option<LookaheadLimiterSettings>,
    commands: CommandWriter<Update>,
    meter: Arc<AtomicU32>,
}

impl LookaheadLimiterHandle {
    /// Returns the highest gain reduction in the most recently rendered block, in positive dB.
    #[must_use]
    pub fn gain_reduction_db(&self) -> f32 {
        f32::from_bits(self.meter.load(Ordering::Relaxed))
    }

    /// Returns the target settings and whether the limiter is installed.
    #[must_use]
    pub fn settings(&self) -> Option<LookaheadLimiterSettings> {
        self.settings
    }

    pub(crate) fn set_settings(&mut self, settings: Option<LookaheadLimiterSettings>) {
        self.configure(settings, initial_mix(settings), tween(Duration::ZERO));
    }

    pub(crate) fn configure(
        &mut self,
        settings: Option<LookaheadLimiterSettings>,
        mix: f32,
        tween: Tween,
    ) {
        self.settings = settings;
        self.commands.write(Update {
            settings,
            mix: f64::from(mix),
            tween,
        });
    }

    pub(crate) fn set_enabled(&mut self, enabled: bool, tween: Tween) {
        self.set_wet(f32::from(enabled), enabled, tween);
    }

    pub(crate) fn set_wet(&mut self, mix: f32, enabled: bool, tween: Tween) {
        if let Some(mut settings) = self.settings {
            settings.enabled = enabled;
            self.configure(Some(settings), mix, tween);
        }
    }
}

#[derive(Clone, Copy)]
struct Update {
    settings: Option<LookaheadLimiterSettings>,
    mix: f64,
    tween: Tween,
}

pub(crate) struct LookaheadLimiterBuilder {
    settings: Option<LookaheadLimiterSettings>,
    mix: f32,
}

impl LookaheadLimiterBuilder {
    pub(crate) fn new(settings: Option<LookaheadLimiterSettings>) -> Self {
        Self {
            settings,
            mix: initial_mix(settings),
        }
    }

    pub(super) fn with_mix(mut self, mix: f32) -> Self {
        self.mix = mix;
        self
    }
}

impl EffectBuilder for LookaheadLimiterBuilder {
    type Handle = LookaheadLimiterHandle;

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        let (processor, handle) = self.processor();
        (Box::new(processor), handle)
    }
}
impl LookaheadLimiterBuilder {
    pub(crate) fn processor(self) -> (LookaheadLimiter, LookaheadLimiterHandle) {
        let (writer, reader) = command_writer_and_reader();
        let meter = Arc::new(AtomicU32::new(0));
        let mix = f64::from(self.mix);
        let effect = LookaheadLimiter {
            settings: self.settings,
            commands: reader,
            meter: meter.clone(),
            mix: Parameter::new(Value::Fixed(mix), mix),
            sample_rate: 48_000,
            delay_frames: 1,
            tap: DelayTap::new(1),
            attack_frames: 1,
            ceiling: 1.0,
            release_step: 1.0,
            envelope: 1.0,
            attack_sum: 0.0,
            fresh_sum: 0.0,
            fresh_count: 0,
            history: VecDeque::with_capacity(MAX_LOOKAHEAD_FRAMES + 1),
            peaks: VecDeque::with_capacity(MAX_LOOKAHEAD_FRAMES + 1),
            attack: VecDeque::with_capacity(MAX_LOOKAHEAD_FRAMES),
            index: 0,
        };
        let handle = LookaheadLimiterHandle {
            settings: self.settings,
            commands: writer,
            meter,
        };
        (effect, handle)
    }
}

fn initial_mix(settings: Option<LookaheadLimiterSettings>) -> f32 {
    f32::from(settings.is_some_and(|settings| settings.enabled))
}

struct Peak {
    index: usize,
    magnitude: f32,
}

pub(crate) const fn memory_bytes() -> usize {
    (MAX_LOOKAHEAD_FRAMES + 1) * (size_of::<Frame>() + size_of::<Peak>())
        + MAX_LOOKAHEAD_FRAMES * size_of::<f64>()
}

pub(crate) struct LookaheadLimiter {
    settings: Option<LookaheadLimiterSettings>,
    commands: CommandReader<Update>,
    meter: Arc<AtomicU32>,
    mix: Parameter<f64>,
    sample_rate: u32,
    delay_frames: usize,
    tap: DelayTap,
    attack_frames: usize,
    ceiling: f64,
    release_step: f64,
    envelope: f64,
    attack_sum: f64,
    fresh_sum: f64,
    fresh_count: usize,
    history: VecDeque<Frame>,
    peaks: VecDeque<Peak>,
    attack: VecDeque<f64>,
    index: usize,
}

impl LookaheadLimiter {
    pub(crate) fn delay(&self) -> u32 {
        if self.settings.is_some() {
            self.delay_frames as u32
        } else {
            0
        }
    }
    pub(crate) fn reduction(&self) -> f32 {
        f32::from_bits(self.meter.load(Ordering::Relaxed))
    }
    fn configure(&mut self, reset: bool) {
        let Some(settings) = self.settings else {
            self.history.clear();
            self.reset_detection();
            return;
        };
        let samples_per_ms = f64::from(self.sample_rate) / 1000.0;
        let delay = ((f64::from(settings.lookahead_ms) * samples_per_ms).round() as usize)
            .clamp(1, MAX_LOOKAHEAD_FRAMES);
        let attack =
            ((f64::from(settings.attack_ms) * samples_per_ms).round() as usize).clamp(1, delay);
        if reset {
            self.tap = DelayTap::new(delay);
        }
        self.delay_frames = delay;
        if self.attack_frames != attack {
            while self.attack.len() > attack {
                self.attack.pop_front();
            }
            self.attack_sum = self.attack.iter().sum();
            self.fresh_sum = 0.;
            self.fresh_count = 0;
            self.attack_frames = attack;
        }
        self.ceiling = 10.0_f64.powf(f64::from(settings.ceiling_db) / 20.0);
        self.release_step = -(-1.0 / (f64::from(settings.release_ms) * samples_per_ms)).exp_m1();
    }

    fn reset_detection(&mut self) {
        self.peaks.clear();
        self.attack.clear();
        self.attack_sum = 0.0;
        self.fresh_sum = 0.;
        self.fresh_count = 0;
        self.envelope = 1.0;
    }

    fn delayed_frame(&mut self, input: Frame) -> Frame {
        if self.history.len() == MAX_LOOKAHEAD_FRAMES + 1 {
            self.history.pop_front();
        }
        self.history.push_back(input);
        // A longer live tap might still precede the first recorded sample.
        let target = (self.history.len() > self.delay_frames).then_some(self.delay_frames);
        self.tap.read(target, |delay| {
            self.history
                .len()
                .checked_sub(delay + 1)
                .and_then(|index| self.history.get(index))
                .copied()
                .unwrap_or(Frame::ZERO)
        })
    }

    fn track_peak(&mut self, magnitude: f32) -> f32 {
        let index = self.index;
        self.index = index.wrapping_add(1);
        while self.peaks.front().is_some_and(|peak| {
            index.wrapping_sub(peak.index) > self.tap.longest_active_delay().max(self.delay_frames)
        }) {
            self.peaks.pop_front();
        }
        while self
            .peaks
            .back()
            .is_some_and(|peak| peak.magnitude <= magnitude)
        {
            self.peaks.pop_back();
        }
        self.peaks.push_back(Peak { index, magnitude });
        self.peaks.front().map_or(0.0, |peak| peak.magnitude)
    }

    fn limit_gain(&mut self, input: Frame, delayed: Frame) -> f64 {
        let peak = f64::from(self.track_peak(peak_amplitude(input)));
        let target = self.ceiling / peak.max(self.ceiling);
        self.envelope = target.min(self.envelope + self.release_step * (target - self.envelope));

        if self.envelope.abs() < 1e-24 {
            self.envelope = 0.;
        }
        // Every detector window contributing to the attack average includes the delayed sample.
        // Instant reduction in the detector plus this moving average gives a finite attack.
        while self.attack.len() >= self.attack_frames {
            self.attack_sum -= self.attack.pop_front().unwrap_or(0.0);
        }
        self.attack.push_back(self.envelope);
        self.attack_sum += self.envelope;
        // Rebase once per complete window without an O(window) callback spike.
        self.fresh_sum += self.envelope;
        self.fresh_count += 1;
        if self.fresh_count == self.attack_frames {
            self.attack_sum = self.fresh_sum;
            self.fresh_sum = 0.;
            self.fresh_count = 0;
        }
        let average = self.attack_sum / self.attack.len() as f64;

        // A latency or ceiling edit can leave older samples outside the new detector history.
        // Bound their gain too, using one gain for both channels.
        let safe_gain = self.ceiling / f64::from(peak_amplitude(delayed)).max(self.ceiling);
        average.max(0.0).min(safe_gain)
    }
}

impl Effect for LookaheadLimiter {
    fn init(&mut self, sample_rate: u32, _: usize) {
        self.on_change_sample_rate(sample_rate);
    }

    fn on_change_sample_rate(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(1);
        self.history.clear();
        self.reset_detection();
        self.configure(true);
    }

    fn on_start_processing(&mut self) {
        if let Some(update) = self.commands.read() {
            let newly_enabled = self.settings.is_none();
            self.settings = update.settings;
            self.configure(newly_enabled);
            set_parameter(&mut self.mix, update.mix.into(), update.tween);
        }
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, info: &Info) {
        let mut lowest_gain = 1.0_f32;
        if self.settings.is_none() {
            for frame in input {
                *frame = sanitize_frame(*frame);
            }
        } else {
            let len = input.len() as f64;
            self.mix.update(dt * len, info);
            for (index, frame) in input.iter_mut().enumerate() {
                let sample = sanitize_frame(*frame);
                let delayed = self.delayed_frame(sample);
                let limited = self.limit_gain(sample, delayed);
                let mix = self
                    .mix
                    .interpolated_value((index + 1) as f64 / len)
                    .clamp(0., 1.);
                let gain = ((1.0 - mix) + mix * limited) as f32;
                *frame = delayed * gain;
                if mix == 1.0 {
                    // Round the last multiply to the sample-peak ceiling as well.
                    let ceiling = self.ceiling as f32;
                    frame.left = frame.left.clamp(-ceiling, ceiling);
                    frame.right = frame.right.clamp(-ceiling, ceiling);
                }
                lowest_gain = lowest_gain.min(gain);
            }
        }
        let reduction = if lowest_gain < 1.0 {
            -20.0 * lowest_gain.max(f32::MIN_POSITIVE).log10()
        } else {
            0.0
        };
        self.meter.store(reduction.to_bits(), Ordering::Relaxed);
    }
}

fn peak_amplitude(frame: Frame) -> f32 {
    frame.left.abs().max(frame.right.abs())
}

#[cfg(test)]
mod tests {
    use kira::info::MockInfoBuilder;

    use super::*;

    #[test]
    fn shrink_keeps_old_peak_until_crossfade_and_rebases_attack() {
        let settings = LookaheadLimiterSettings {
            lookahead_ms: 10.,
            attack_ms: 3.,
            ..Default::default()
        };
        let (mut limiter, mut handle) = LookaheadLimiterBuilder::new(Some(settings)).processor();
        limiter.init(48_000, 128);
        let info = MockInfoBuilder::new().build();
        let dt = 1. / 48000.;
        limiter.process(&mut [Frame::ZERO; 500], dt, &info);
        limiter.process(&mut [Frame::from_mono(4.)], dt, &info);
        handle.set_settings(Some(LookaheadLimiterSettings {
            lookahead_ms: 1.,
            attack_ms: 0.5,
            ..settings
        }));
        limiter.on_start_processing();
        limiter.process(&mut [Frame::ZERO; 120], dt, &info);
        assert_eq!(limiter.peaks.front().unwrap().magnitude, 4.);
        assert_eq!(limiter.attack_sum, limiter.attack.iter().sum::<f64>());
        limiter.process(&mut [Frame::ZERO; 9], dt, &info);
        assert_eq!(limiter.peaks.front().unwrap().magnitude, 0.);
    }

    #[test]
    fn each_complete_attack_window_discards_prior_roundoff() {
        let (mut limiter, _) = LookaheadLimiterBuilder::new(Some(Default::default())).processor();
        limiter.init(48000, 128);
        let info = MockInfoBuilder::new().build();
        let mut samples = vec![Frame::ZERO; limiter.attack_frames];
        for n in 1..=64 {
            for (index, sample) in samples.iter_mut().enumerate() {
                *sample = Frame::from_mono(1. + ((index * n) % 73) as f32 / 7.);
            }
            limiter.process(&mut samples, 1. / 48000., &info);
            assert_eq!(limiter.attack_sum, limiter.attack.iter().sum::<f64>());
        }
    }

    #[test]
    fn release_reaches_unity_at_192_khz() {
        let (mut effect, handle) = LookaheadLimiterBuilder::new(Some(LookaheadLimiterSettings {
            release_ms: 1_000.0,
            ..Default::default()
        }))
        .build();
        effect.init(192_000, 128);
        let info = MockInfoBuilder::new().build();
        let dt = 1.0 / 192_000.0;
        for _ in 0..32 {
            effect.process(&mut [Frame::from_mono(4.0); 128], dt, &info);
        }
        assert!(handle.gain_reduction_db() > 10.0);
        let quiet = Frame::from_mono(0.25);
        let mut block = [quiet; 128];
        for _ in 0..(20 * 192_000 / 128) {
            block.fill(quiet);
            effect.process(&mut block, dt, &info);
        }
        assert_eq!(handle.gain_reduction_db(), 0.0);
        assert_eq!(block, [quiet; 128]);
    }

    #[test]
    fn live_lookahead_crossfades_between_taps_and_keeps_the_ceiling() {
        let settings = LookaheadLimiterSettings {
            ceiling_db: -3.0,
            ..Default::default()
        };
        let ceiling = 10.0_f32.powf(settings.ceiling_db / 20.0);
        let (mut effect, mut handle) = LookaheadLimiterBuilder::new(Some(settings)).build();
        effect.init(48_000, 128);
        let info = MockInfoBuilder::new().build();
        let signal = |index: usize| {
            let x = (std::f32::consts::TAU * (index % 480) as f32 / 480.0).sin() * 1.3;
            Frame::new(x, -0.5 * x)
        };
        let mut pre_roll: Vec<_> = (0..2520).map(signal).collect();
        for block in pre_roll.chunks_mut(128) {
            effect.process(block, 1.0 / 48_000.0, &info);
        }
        handle.set_settings(Some(LookaheadLimiterSettings {
            lookahead_ms: 20.0,
            ..settings
        }));
        effect.on_start_processing();
        let mut output: Vec<_> = (2520..2776).map(signal).collect();
        for block in output.chunks_mut(128) {
            effect.process(block, 1.0 / 48_000.0, &info);
        }
        let mut previous = pre_roll.last().unwrap().left;
        for frame in &output {
            assert!(frame.left.is_finite() && frame.left.abs() <= ceiling);
            assert!((frame.right + frame.left * 0.5).abs() < 1e-6);
            assert!(
                (frame.left - previous).abs() < 0.04,
                "{previous} -> {}",
                frame.left
            );
            previous = frame.left;
        }
        assert!((output[240].left + ceiling).abs() < 1e-4);
    }
}

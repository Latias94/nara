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

use super::{DspParameterError, finite_range};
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

pub(crate) struct LookaheadLimiterBuilder(pub(crate) Option<LookaheadLimiterSettings>);

impl EffectBuilder for LookaheadLimiterBuilder {
    type Handle = LookaheadLimiterHandle;

    fn build(self) -> (Box<dyn Effect>, Self::Handle) {
        let (writer, reader) = command_writer_and_reader();
        let meter = Arc::new(AtomicU32::new(0));
        let mix = f64::from(initial_mix(self.0));
        let effect = LookaheadLimiter {
            settings: self.0,
            commands: reader,
            meter: meter.clone(),
            mix: Parameter::new(Value::Fixed(mix), mix),
            sample_rate: 48_000,
            delay_frames: 1,
            attack_frames: 1,
            ceiling: 1.0,
            release_step: 1.0,
            envelope: 1.0,
            attack_sum: 0.0,
            history: VecDeque::with_capacity(MAX_LOOKAHEAD_FRAMES + 1),
            peaks: VecDeque::with_capacity(MAX_LOOKAHEAD_FRAMES + 1),
            attack: VecDeque::with_capacity(MAX_LOOKAHEAD_FRAMES),
            index: 0,
        };
        let handle = LookaheadLimiterHandle {
            settings: self.0,
            commands: writer,
            meter,
        };
        (Box::new(effect), handle)
    }
}

fn initial_mix(settings: Option<LookaheadLimiterSettings>) -> f32 {
    f32::from(settings.is_some_and(|settings| settings.enabled))
}

struct Peak {
    index: usize,
    magnitude: f32,
}

struct LookaheadLimiter {
    settings: Option<LookaheadLimiterSettings>,
    commands: CommandReader<Update>,
    meter: Arc<AtomicU32>,
    mix: Parameter<f64>,
    sample_rate: u32,
    delay_frames: usize,
    attack_frames: usize,
    ceiling: f32,
    release_step: f32,
    envelope: f32,
    attack_sum: f64,
    history: VecDeque<Frame>,
    peaks: VecDeque<Peak>,
    attack: VecDeque<f32>,
    index: usize,
}

impl LookaheadLimiter {
    fn configure(&mut self) {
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
        let ceiling = 10.0_f32.powf(settings.ceiling_db / 20.0);
        if self.delay_frames != delay || self.attack_frames != attack || self.ceiling != ceiling {
            self.reset_detection();
        }
        self.delay_frames = delay;
        self.attack_frames = attack;
        self.ceiling = ceiling;
        self.release_step =
            (-(-1.0 / (f64::from(settings.release_ms) * samples_per_ms)).exp_m1()) as f32;
    }

    fn reset_detection(&mut self) {
        self.peaks.clear();
        self.attack.clear();
        self.attack_sum = 0.0;
        self.envelope = 1.0;
    }

    fn delayed_frame(&mut self, input: Frame) -> Frame {
        if self.history.len() == MAX_LOOKAHEAD_FRAMES + 1 {
            self.history.pop_front();
        }
        self.history.push_back(input);
        self.history
            .len()
            .checked_sub(self.delay_frames + 1)
            .and_then(|index| self.history.get(index))
            .copied()
            .unwrap_or(Frame::ZERO)
    }

    fn track_peak(&mut self, magnitude: f32) -> f32 {
        let index = self.index;
        self.index = index.wrapping_add(1);
        while self
            .peaks
            .front()
            .is_some_and(|peak| index.wrapping_sub(peak.index) > self.delay_frames)
        {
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

    fn limit_gain(&mut self, input: Frame, delayed: Frame) -> f32 {
        let peak = self.track_peak(peak_amplitude(input));
        let target = self.ceiling / peak.max(self.ceiling);
        self.envelope = target.min(self.envelope + self.release_step * (target - self.envelope));

        // Every detector window contributing to the attack average includes the delayed sample.
        // Instant reduction in the detector plus this moving average gives a finite attack.
        if self.attack.len() == self.attack_frames {
            self.attack_sum -= f64::from(self.attack.pop_front().unwrap_or(0.0));
        }
        self.attack.push_back(self.envelope);
        self.attack_sum += f64::from(self.envelope);
        let average = (self.attack_sum / self.attack.len() as f64) as f32;

        // A latency or ceiling edit can leave older samples outside the new detector history.
        // Bound their gain too, using one gain for both channels.
        let safe_gain = self.ceiling / peak_amplitude(delayed).max(self.ceiling);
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
        self.configure();
    }

    fn on_start_processing(&mut self) {
        if let Some(update) = self.commands.read() {
            self.settings = update.settings;
            self.configure();
            if update.tween.duration.is_zero() {
                self.mix = Parameter::new(Value::Fixed(update.mix), update.mix);
            } else {
                self.mix.set(Value::Fixed(update.mix), update.tween);
            }
        }
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, info: &Info) {
        let mut lowest_gain = 1.0_f32;
        if self.settings.is_none() {
            for frame in input {
                *frame = sanitize(*frame);
            }
        } else {
            let len = input.len() as f64;
            self.mix.update(dt * len, info);
            for (index, frame) in input.iter_mut().enumerate() {
                let sample = sanitize(*frame);
                let delayed = self.delayed_frame(sample);
                let limited = self.limit_gain(sample, delayed);
                let mix = self.mix.interpolated_value((index + 1) as f64 / len) as f32;
                let gain = (1.0 - mix) + mix * limited;
                *frame = delayed * gain;
                lowest_gain = lowest_gain.min(gain);
            }
        }
        let reduction = (-20.0 * lowest_gain.max(f32::MIN_POSITIVE).log10()).max(0.0);
        self.meter.store(reduction.to_bits(), Ordering::Relaxed);
    }
}

fn sanitize(frame: Frame) -> Frame {
    fn sample(value: f32) -> f32 {
        if value.is_finite() { value } else { 0.0 }
    }
    Frame::new(sample(frame.left), sample(frame.right))
}

fn peak_amplitude(frame: Frame) -> f32 {
    frame.left.abs().max(frame.right.abs())
}

use std::time::Duration;

use kira::{
    Decibels, Tween,
    effect::{
        Effect, EffectBuilder,
        compressor::{CompressorBuilder, CompressorHandle},
        distortion::{DistortionBuilder, DistortionHandle, DistortionKind as KiraDistortionKind},
        eq_filter::{EqFilterBuilder, EqFilterHandle, EqFilterKind},
        reverb::ReverbHandle,
    },
};

use crate::mixer::tween;

use super::{
    DspParameterError, FilterBuilder, FilterHandle, LookaheadLimiterBuilder,
    LookaheadLimiterHandle, LookaheadLimiterSettings,
    delay::{self, DelaySettings, MAX_DELAY_SECONDS, RingDelayBuilder, RingDelayHandle},
    finite_range, limiter, reverb_builder, safe_frequency, validate_frequency, validate_mix,
    validate_reverb,
};

/// Frequencies retained by a bus filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum FilterMode {
    LowPass = 0,
    BandPass = 1,
    HighPass = 2,
}

/// Shape of a parametric EQ band.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum EqBandKind {
    Bell = 0,
    LowShelf = 1,
    HighShelf = 2,
}

/// Transfer curve for a bus distortion effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum DistortionKind {
    HardClip = 0,
    SoftClip = 1,
}

/// An ordered bus insert. Mix values are in `0.0..=1.0`, frequencies are in Hz, and delay
/// feedback is a linear gain. Settings are checked when installing or cooking a chain.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(deny_unknown_fields))]
pub enum BusEffectConfig {
    Filter {
        mode: FilterMode,
        cutoff_hz: f32,
        resonance: f32,
        mix: f32,
    },
    EqBand {
        kind: EqBandKind,
        frequency_hz: f32,
        gain_db: f32,
        q: f32,
    },
    Compressor {
        threshold_db: f32,
        ratio: f32,
        attack_ms: f32,
        release_ms: f32,
        makeup_gain_db: f32,
        mix: f32,
    },
    Delay {
        delay_seconds: f32,
        feedback: f32,
        damping_hz: Option<f32>,
        mix: f32,
    },
    Distortion {
        kind: DistortionKind,
        drive_db: f32,
        mix: f32,
    },
    Reverb {
        feedback: f32,
        damping: f32,
        stereo_width: f32,
        mix: f32,
    },
    LookaheadLimiter(LookaheadLimiterSettings),
}

impl BusEffectConfig {
    pub fn validate(&self) -> Result<(), DspParameterError> {
        match *self {
            Self::Filter {
                cutoff_hz,
                resonance,
                mix,
                ..
            } => {
                validate_frequency("cutoff_hz", cutoff_hz)?;
                finite_range("resonance", resonance, 0.0..=1.0)?;
                validate_mix(mix)
            }
            Self::EqBand {
                frequency_hz,
                gain_db,
                q,
                ..
            } => {
                validate_frequency("frequency_hz", frequency_hz)?;
                finite_range("gain_db", gain_db, -24.0..=24.0)?;
                finite_range("q", q, 0.01..=20.0)
            }
            Self::Compressor {
                threshold_db,
                ratio,
                attack_ms,
                release_ms,
                makeup_gain_db,
                mix,
            } => {
                finite_range("threshold_db", threshold_db, -80.0..=0.0)?;
                finite_range("ratio", ratio, 1.0..=100.0)?;
                finite_range("attack_ms", attack_ms, 0.1..=500.0)?;
                finite_range("release_ms", release_ms, 5.0..=5000.0)?;
                finite_range("makeup_gain_db", makeup_gain_db, -24.0..=24.0)?;
                validate_mix(mix)
            }
            Self::Delay {
                delay_seconds,
                feedback,
                damping_hz,
                mix,
            } => {
                finite_range("delay_seconds", delay_seconds, 0.001..=MAX_DELAY_SECONDS)?;
                finite_range("feedback", feedback, 0.0..=0.99)?;
                if let Some(hz) = damping_hz {
                    validate_frequency("damping_hz", hz)?;
                }
                validate_mix(mix)
            }
            Self::Distortion { drive_db, mix, .. } => {
                finite_range("drive_db", drive_db, 0.0..=48.0)?;
                validate_mix(mix)
            }
            Self::Reverb {
                feedback,
                damping,
                stereo_width,
                mix,
            } => {
                validate_reverb(feedback, damping, stereo_width)?;
                validate_mix(mix)
            }
            Self::LookaheadLimiter(settings) => settings.validate(),
        }
    }

    pub(super) fn buffer_bytes(self, sample_rate: u32) -> usize {
        match self {
            Self::Delay { .. } => delay::memory_bytes(sample_rate),
            Self::Reverb { .. } => {
                // Kira 0.12.6 Freeverb's stereo comb and all-pass lines total 25,450
                // samples at 44.1 kHz. Scaling the sum bounds its individually rounded lines.
                let samples = (25_450 * u64::from(sample_rate.max(200))).div_ceil(44_100);
                usize::try_from(samples * size_of::<f32>() as u64).unwrap_or(usize::MAX)
            }
            Self::LookaheadLimiter(_) => limiter::memory_bytes(),
            _ => 0,
        }
    }

    pub(crate) fn same_kind(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }

    pub(crate) fn same_layout(self, other: Self) -> bool {
        match (self, other) {
            (Self::Filter { mode: left, .. }, Self::Filter { mode: right, .. }) => left == right,
            (Self::EqBand { kind: left, .. }, Self::EqBand { kind: right, .. }) => left == right,
            (Self::Distortion { kind: left, .. }, Self::Distortion { kind: right, .. }) => {
                left == right
            }
            _ => self.same_kind(other),
        }
    }
}

fn kira_eq_kind(kind: EqBandKind) -> EqFilterKind {
    match kind {
        EqBandKind::Bell => EqFilterKind::Bell,
        EqBandKind::LowShelf => EqFilterKind::LowShelf,
        EqBandKind::HighShelf => EqFilterKind::HighShelf,
    }
}

fn kira_distortion_kind(kind: DistortionKind) -> KiraDistortionKind {
    match kind {
        DistortionKind::HardClip => KiraDistortionKind::HardClip,
        DistortionKind::SoftClip => KiraDistortionKind::SoftClip,
    }
}

fn milliseconds(ms: f32) -> Duration {
    Duration::from_secs_f64(f64::from(ms) / 1000.0)
}

#[derive(Clone, Copy)]
pub(super) struct EffectState {
    pub(super) config: BusEffectConfig,
    mix: f32,
    bypassed: bool,
}

impl From<BusEffectConfig> for EffectState {
    fn from(config: BusEffectConfig) -> Self {
        use BusEffectConfig::*;
        let mix = match config {
            Filter { mix, .. }
            | Compressor { mix, .. }
            | Delay { mix, .. }
            | Distortion { mix, .. }
            | Reverb { mix, .. } => mix,
            EqBand { .. } | LookaheadLimiter(_) => 1.0,
        };
        Self {
            config,
            mix,
            bypassed: matches!(config, LookaheadLimiter(settings) if !settings.enabled),
        }
    }
}

impl EffectState {
    fn wet(self) -> f32 {
        if self.bypassed { 0.0 } else { self.mix }
    }

    pub(super) fn build(self, sample_rate: u32) -> (Box<dyn Effect>, EffectControl) {
        use BusEffectConfig::*;
        let mix = self.wet();
        let frequency = |hz| safe_frequency(f64::from(hz), f64::from(sample_rate));
        let (effect, handle) = match self.config {
            Filter {
                mode,
                cutoff_hz,
                resonance,
                ..
            } => {
                let (effect, handle) = FilterBuilder {
                    mode,
                    cutoff: f64::from(cutoff_hz),
                    resonance: f64::from(resonance),
                    mix,
                }
                .build();
                (effect, Handle::Filter(handle))
            }
            EqBand {
                kind,
                frequency_hz,
                gain_db,
                q,
            } => {
                let (effect, handle) = EqFilterBuilder::new(
                    kira_eq_kind(kind),
                    frequency(frequency_hz),
                    Decibels(gain_db * mix),
                    f64::from(q),
                )
                .build();
                (effect, Handle::EqBand(handle))
            }
            Compressor {
                threshold_db,
                ratio,
                attack_ms,
                release_ms,
                makeup_gain_db,
                ..
            } => {
                let (effect, handle) = CompressorBuilder::new()
                    .threshold(f64::from(threshold_db))
                    .ratio(f64::from(ratio))
                    .attack_duration(milliseconds(attack_ms))
                    .release_duration(milliseconds(release_ms))
                    .makeup_gain(Decibels(makeup_gain_db))
                    .mix(mix)
                    .build();
                (effect, Handle::Compressor(handle))
            }
            Delay {
                delay_seconds,
                feedback,
                damping_hz,
                ..
            } => {
                let settings = DelaySettings {
                    seconds: delay_seconds,
                    feedback,
                    damping_hz,
                };
                let (effect, handle) = RingDelayBuilder(settings, mix).build();
                (effect, Handle::Delay(handle))
            }
            Distortion { kind, drive_db, .. } => {
                let (effect, handle) = DistortionBuilder::new()
                    .kind(kira_distortion_kind(kind))
                    .drive(drive_db)
                    .mix(mix)
                    .build();
                (effect, Handle::Distortion(handle))
            }
            Reverb {
                feedback,
                damping,
                stereo_width,
                ..
            } => {
                let (effect, handle) = reverb_builder(feedback, damping, stereo_width, mix).build();
                (effect, Handle::Reverb(handle))
            }
            LookaheadLimiter(mut settings) => {
                settings.enabled = !self.bypassed;
                let (effect, handle) = LookaheadLimiterBuilder::new(Some(settings))
                    .with_mix(mix)
                    .build();
                (effect, Handle::Limiter(handle))
            }
        };
        (
            effect,
            EffectControl {
                handle,
                state: self,
                sample_rate,
            },
        )
    }
}

enum Handle {
    Filter(FilterHandle),
    EqBand(EqFilterHandle),
    Compressor(CompressorHandle),
    Delay(RingDelayHandle),
    Distortion(DistortionHandle),
    Reverb(ReverbHandle),
    Limiter(LookaheadLimiterHandle),
}

pub(crate) struct EffectControl {
    handle: Handle,
    pub(super) state: EffectState,
    sample_rate: u32,
}

impl EffectControl {
    pub(crate) fn config(&self) -> BusEffectConfig {
        self.state.config
    }

    pub(super) fn configure(&mut self, config: BusEffectConfig, tween: Tween) {
        use BusEffectConfig::*;
        let previous = self.state;
        self.state = config.into();
        if previous.config == config
            && previous.wet() == self.state.wet()
            && previous.bypassed == self.state.bypassed
        {
            return;
        }
        let wet = self.state.wet();
        let frequency = |hz| safe_frequency(f64::from(hz), f64::from(self.sample_rate));
        match (&mut self.handle, config) {
            (
                Handle::Filter(handle),
                Filter {
                    mode,
                    cutoff_hz,
                    resonance,
                    ..
                },
            ) => {
                handle.set_mode(mode);
                handle.set_cutoff(f64::from(cutoff_hz), tween);
                handle.set_resonance(f64::from(resonance), tween);
                handle.set_mix(wet, tween);
            }
            (
                Handle::EqBand(handle),
                EqBand {
                    kind,
                    frequency_hz,
                    gain_db,
                    q,
                },
            ) => {
                handle.set_kind(kira_eq_kind(kind));
                handle.set_frequency(frequency(frequency_hz), tween);
                handle.set_q(f64::from(q), tween);
                handle.set_gain(gain_db * wet, tween);
            }
            (
                Handle::Compressor(handle),
                Compressor {
                    threshold_db,
                    ratio,
                    attack_ms,
                    release_ms,
                    makeup_gain_db,
                    ..
                },
            ) => {
                handle.set_threshold(f64::from(threshold_db), tween);
                handle.set_ratio(f64::from(ratio), tween);
                handle.set_attack_duration(milliseconds(attack_ms), tween);
                handle.set_release_duration(milliseconds(release_ms), tween);
                handle.set_makeup_gain(Decibels(makeup_gain_db), tween);
                handle.set_mix(wet, tween);
            }
            (
                Handle::Delay(handle),
                Delay {
                    delay_seconds,
                    feedback,
                    damping_hz,
                    ..
                },
            ) => {
                handle.configure(
                    DelaySettings {
                        seconds: delay_seconds,
                        feedback,
                        damping_hz,
                    },
                    tween,
                );
                handle.set_mix(wet, tween);
            }
            (Handle::Distortion(handle), Distortion { kind, drive_db, .. }) => {
                handle.set_kind(kira_distortion_kind(kind));
                handle.set_drive(Decibels(drive_db), tween);
                handle.set_mix(wet, tween);
            }
            (
                Handle::Reverb(handle),
                Reverb {
                    feedback,
                    damping,
                    stereo_width,
                    ..
                },
            ) => {
                handle.set_feedback(f64::from(feedback), tween);
                handle.set_damping(f64::from(damping), tween);
                handle.set_stereo_width(f64::from(stereo_width), tween);
                handle.set_mix(wet, tween);
            }
            (Handle::Limiter(handle), LookaheadLimiter(settings)) => {
                handle.configure(Some(settings), wet, tween);
            }
            _ => unreachable!("only matching effect kinds are updated in place"),
        }
    }

    pub(crate) fn set_mix(&mut self, mix: Option<f32>, bypassed: Option<bool>, tween: Tween) {
        if mix.is_none() && bypassed.is_none() {
            return;
        }
        self.state.mix = mix.unwrap_or(self.state.mix);
        self.state.bypassed = bypassed.unwrap_or(self.state.bypassed);
        let mix = self.state.wet();
        match &mut self.handle {
            Handle::Filter(handle) => handle.set_mix(mix, tween),
            Handle::EqBand(handle) => {
                if let BusEffectConfig::EqBand { gain_db, .. } = self.state.config {
                    handle.set_gain(gain_db * mix, tween);
                }
            }
            Handle::Compressor(handle) => handle.set_mix(mix, tween),
            Handle::Delay(handle) => handle.set_mix(mix, tween),
            Handle::Distortion(handle) => handle.set_mix(mix, tween),
            Handle::Reverb(handle) => handle.set_mix(mix, tween),
            Handle::Limiter(handle) => handle.set_wet(mix, !self.state.bypassed, tween),
        }
    }

    pub(crate) fn set_filter_cutoff(&mut self, hz: f32, tween: Tween) -> Option<()> {
        let Handle::Filter(handle) = &mut self.handle else {
            return None;
        };
        if let BusEffectConfig::Filter { cutoff_hz, .. } = &mut self.state.config {
            *cutoff_hz = hz;
        }
        handle.set_cutoff(f64::from(hz), tween);
        Some(())
    }

    pub(crate) fn limiter(&self) -> Option<&LookaheadLimiterHandle> {
        match &self.handle {
            Handle::Limiter(handle) => Some(handle),
            _ => None,
        }
    }

    pub(crate) fn set_limiter_settings(
        &mut self,
        settings: LookaheadLimiterSettings,
    ) -> Option<()> {
        let Handle::Limiter(handle) = &mut self.handle else {
            return None;
        };
        self.state.config = BusEffectConfig::LookaheadLimiter(settings);
        self.state.bypassed = !settings.enabled;
        handle.configure(Some(settings), self.state.wet(), tween(Duration::ZERO));
        Some(())
    }
}

use std::time::Duration;

use kira::{
    Decibels, Tween,
    effect::{
        Effect, EffectBuilder,
        compressor::{CompressorBuilder, CompressorHandle},
        delay::{DelayBuilder, DelayHandle},
        distortion::{DistortionBuilder, DistortionHandle, DistortionKind as KiraDistortionKind},
        eq_filter::{EqFilterBuilder, EqFilterHandle, EqFilterKind},
        filter::{FilterHandle, FilterMode as KiraFilterMode},
        reverb::ReverbHandle,
    },
};

use crate::mixer::{decibels, tween};

use super::{
    DspParameterError, LookaheadLimiterBuilder, LookaheadLimiterHandle, LookaheadLimiterSettings,
    finite_range, low_pass, reverb_builder, validate_frequency, validate_mix, validate_reverb,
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
                finite_range("delay_seconds", delay_seconds, 0.001..=2.0)?;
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

    pub(super) fn build(self) -> (Box<dyn Effect>, EffectControl) {
        let (effect, handle, mix) = match self {
            Self::Filter {
                mode,
                cutoff_hz,
                resonance,
                mix,
            } => {
                let mode = match mode {
                    FilterMode::LowPass => KiraFilterMode::LowPass,
                    FilterMode::BandPass => KiraFilterMode::BandPass,
                    FilterMode::HighPass => KiraFilterMode::HighPass,
                };
                let (effect, handle) = low_pass(cutoff_hz)
                    .mode(mode)
                    .resonance(f64::from(resonance))
                    .mix(mix)
                    .build();
                (effect, Handle::Filter(handle), mix)
            }
            Self::EqBand {
                kind,
                frequency_hz,
                gain_db,
                q,
            } => {
                let kind = match kind {
                    EqBandKind::Bell => EqFilterKind::Bell,
                    EqBandKind::LowShelf => EqFilterKind::LowShelf,
                    EqBandKind::HighShelf => EqFilterKind::HighShelf,
                };
                let (effect, handle) = EqFilterBuilder::new(
                    kind,
                    f64::from(frequency_hz),
                    Decibels(gain_db),
                    f64::from(q),
                )
                .build();
                (effect, Handle::EqBand { handle, gain_db }, 1.0)
            }
            Self::Compressor {
                threshold_db,
                ratio,
                attack_ms,
                release_ms,
                makeup_gain_db,
                mix,
            } => {
                let (effect, handle) = CompressorBuilder::new()
                    .threshold(f64::from(threshold_db))
                    .ratio(f64::from(ratio))
                    .attack_duration(Duration::from_secs_f64(f64::from(attack_ms) / 1000.0))
                    .release_duration(Duration::from_secs_f64(f64::from(release_ms) / 1000.0))
                    .makeup_gain(Decibels(makeup_gain_db))
                    .mix(mix)
                    .build();
                (effect, Handle::Compressor(handle), mix)
            }
            Self::Delay {
                delay_seconds,
                feedback,
                damping_hz,
                mix,
            } => {
                let mut builder = DelayBuilder::new()
                    .delay_time(Duration::from_secs_f64(f64::from(delay_seconds)))
                    .feedback(decibels(feedback))
                    .mix(mix);
                if let Some(hz) = damping_hz {
                    builder = builder.with_feedback_effect(low_pass(hz));
                }
                let (effect, handle) = builder.build();
                (effect, Handle::Delay(handle), mix)
            }
            Self::Distortion {
                kind,
                drive_db,
                mix,
            } => {
                let kind = match kind {
                    DistortionKind::HardClip => KiraDistortionKind::HardClip,
                    DistortionKind::SoftClip => KiraDistortionKind::SoftClip,
                };
                let (effect, handle) = DistortionBuilder::new()
                    .kind(kind)
                    .drive(drive_db)
                    .mix(mix)
                    .build();
                (effect, Handle::Distortion(handle), mix)
            }
            Self::Reverb {
                feedback,
                damping,
                stereo_width,
                mix,
            } => {
                let (effect, handle) = reverb_builder(feedback, damping, stereo_width, mix).build();
                (effect, Handle::Reverb(handle), mix)
            }
            Self::LookaheadLimiter(settings) => {
                let (effect, handle) = LookaheadLimiterBuilder(Some(settings)).build();
                (effect, Handle::Limiter(handle), 1.0)
            }
        };
        let bypassed = matches!(self, Self::LookaheadLimiter(settings) if !settings.enabled);
        (
            effect,
            EffectControl {
                handle,
                mix,
                bypassed,
            },
        )
    }
}

enum Handle {
    Filter(FilterHandle),
    EqBand {
        handle: EqFilterHandle,
        gain_db: f32,
    },
    Compressor(CompressorHandle),
    Delay(DelayHandle),
    Distortion(DistortionHandle),
    Reverb(ReverbHandle),
    Limiter(LookaheadLimiterHandle),
}

pub(crate) struct EffectControl {
    handle: Handle,
    mix: f32,
    bypassed: bool,
}

impl EffectControl {
    pub(crate) fn set_mix(&mut self, mix: Option<f32>, bypassed: Option<bool>, tween: Tween) {
        if mix.is_none() && bypassed.is_none() {
            return;
        }
        if let Some(mix) = mix {
            self.mix = mix;
        }
        if let Some(bypassed) = bypassed {
            self.bypassed = bypassed;
        }
        let mix = if self.bypassed { 0.0 } else { self.mix };
        match &mut self.handle {
            Handle::Filter(handle) => handle.set_mix(mix, tween),
            Handle::EqBand { handle, gain_db } => handle.set_gain(*gain_db * mix, tween),
            Handle::Compressor(handle) => handle.set_mix(mix, tween),
            Handle::Delay(handle) => handle.set_mix(mix, tween),
            Handle::Distortion(handle) => handle.set_mix(mix, tween),
            Handle::Reverb(handle) => handle.set_mix(mix, tween),
            Handle::Limiter(handle) => handle.set_wet(mix, !self.bypassed, tween),
        }
    }

    pub(crate) fn filter(&mut self) -> Option<&mut FilterHandle> {
        match &mut self.handle {
            Handle::Filter(handle) => Some(handle),
            _ => None,
        }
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
        self.bypassed = !settings.enabled;
        let mix = if self.bypassed { 0.0 } else { self.mix };
        handle.configure(Some(settings), mix, tween(Duration::ZERO));
        Some(())
    }
}

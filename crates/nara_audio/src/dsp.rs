mod chain;
mod effects;
mod limiter;

pub(crate) use chain::EffectChainControl;
pub(crate) use effects::EffectControl;
pub use effects::{BusEffectConfig, DistortionKind, EqBandKind, FilterMode};
pub(crate) use limiter::LookaheadLimiterBuilder;
pub use limiter::{LookaheadLimiterHandle, LookaheadLimiterSettings};

use std::ops::RangeInclusive;

use kira::effect::{filter::FilterBuilder, reverb::ReverbBuilder};

/// Maximum number of ordered inserts on a bus, including the master insert chain.
pub const MAX_EFFECTS_PER_BUS: usize = 8;

/// A DSP parameter was non-finite or outside its supported range.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{parameter} must be finite and in {min}..={max} (got {value})")]
pub struct DspParameterError {
    pub parameter: &'static str,
    pub value: f32,
    pub min: f32,
    pub max: f32,
}

pub(crate) fn finite_range(
    parameter: &'static str,
    value: f32,
    range: RangeInclusive<f32>,
) -> Result<(), DspParameterError> {
    if range.contains(&value) {
        Ok(())
    } else {
        Err(DspParameterError {
            parameter,
            value,
            min: *range.start(),
            max: *range.end(),
        })
    }
}

pub(crate) fn validate_frequency(
    parameter: &'static str,
    hz: f32,
) -> Result<(), DspParameterError> {
    finite_range(parameter, hz, 20.0..=20_000.0)
}

pub(crate) fn validate_mix(mix: f32) -> Result<(), DspParameterError> {
    finite_range("mix", mix, 0.0..=1.0)
}

pub(crate) fn validate_reverb(
    feedback: f32,
    damping: f32,
    stereo_width: f32,
) -> Result<(), DspParameterError> {
    finite_range("feedback", feedback, 0.0..=0.99)?;
    finite_range("damping", damping, 0.0..=1.0)?;
    finite_range("stereo_width", stereo_width, 0.0..=1.0)
}

pub(crate) fn low_pass(cutoff_hz: f32) -> FilterBuilder {
    FilterBuilder::new().cutoff(f64::from(cutoff_hz))
}

pub(crate) fn reverb_builder(
    feedback: f32,
    damping: f32,
    stereo_width: f32,
    mix: f32,
) -> ReverbBuilder {
    ReverbBuilder::new()
        .feedback(f64::from(feedback))
        .damping(f64::from(damping))
        .stereo_width(f64::from(stereo_width))
        .mix(mix)
}

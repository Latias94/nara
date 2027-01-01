mod budget;
mod chain;
mod delay;
mod effects;
mod filter;
mod limiter;
pub(crate) use limiter::LookaheadLimiter;

pub use budget::MAX_MIXER_DSP_MEMORY_BYTES;
pub(crate) use budget::{DspBudget, DspFormat, DspReservation};
pub(crate) use chain::{ChainKind, EffectChainControl, chain_memory_bytes};
pub(crate) use effects::EffectControl;
pub use effects::{BusEffectConfig, DistortionKind, EqBandKind, FilterMode};
pub(crate) use filter::{FilterBuilder, FilterHandle};
pub(crate) use limiter::{LookaheadLimiterBuilder, memory_bytes as limiter_memory_bytes};
pub use limiter::{LookaheadLimiterHandle, LookaheadLimiterSettings};

use std::ops::RangeInclusive;

use kira::{Frame, Parameter, Tween, Tweenable, Value, effect::reverb::ReverbBuilder};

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

pub(crate) fn safe_frequency(hz: f64, sample_rate: f64) -> f64 {
    hz.min((sample_rate * 0.45).min(20_000.0))
}

// Count invalid DSP intermediates at their first protected boundary. This is a
// constant-initialized scalar, scoped by the main-track kernel to a single span.
thread_local! {static INVALID:std::cell::Cell<u64>=const {std::cell::Cell::new(0)};}
pub(crate) fn invalid_samples() -> u64 {
    INVALID.get()
}
pub(crate) fn sanitize_frame(frame: Frame) -> Frame {
    fn sample(value: f32) -> f32 {
        if value.is_finite() {
            value.clamp(-1e6, 1e6)
        } else {
            INVALID.set(INVALID.get().wrapping_add(1));
            0.0
        }
    }
    Frame::new(sample(frame.left), sample(frame.right))
}

pub(crate) fn set_parameter<T: Tweenable>(
    parameter: &mut Parameter<T>,
    target: Value<T>,
    tween: Tween,
) {
    if tween.duration.is_zero() {
        *parameter = Parameter::new(target, parameter.value());
    } else {
        parameter.set(target, tween);
    }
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

fn flush_frame(frame: Frame) -> Frame {
    let flush = |x: f32| if x.abs() < 1e-24 { 0.0 } else { x };
    Frame::new(flush(frame.left), flush(frame.right))
}

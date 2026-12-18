use nara_render_data::{LifetimeRamp, RampLerp};

const MAX_KEYS: usize = 16;

/// A piecewise linear curve over normalized lifetime, with at most 16 keys.
#[derive(Clone, Debug, PartialEq)]
pub struct LifetimeCurve<T> {
    ramp: LifetimeRamp<T>,
}

impl<T: Copy> LifetimeCurve<T> {
    /// Validates finite, strictly increasing key times in `0.0..=1.0`.
    /// Sampling outside the keyed interval uses the closest endpoint.
    pub fn new(keys: &[(f32, T)]) -> Result<Self, LifetimeCurveError> {
        if !(1..=MAX_KEYS).contains(&keys.len()) {
            return Err(LifetimeCurveError::KeyCount(keys.len()));
        }
        let mut previous = f32::NEG_INFINITY;
        for (index, &(time, _)) in keys.iter().enumerate() {
            if !(0.0..=1.0).contains(&time) || time <= previous {
                return Err(LifetimeCurveError::KeyTime { index });
            }
            previous = time;
        }
        Ok(Self {
            ramp: LifetimeRamp::from_stops(keys.iter().copied()),
        })
    }

    #[must_use]
    pub fn constant(value: T) -> Self {
        Self {
            ramp: LifetimeRamp::constant(value),
        }
    }

    #[must_use]
    pub fn linear(start: T, end: T) -> Self {
        Self {
            ramp: LifetimeRamp::linear(start, end),
        }
    }
}

impl<T: RampLerp> LifetimeCurve<T> {
    #[must_use]
    pub fn sample(&self, age: f32) -> T {
        self.ramp.sample(age)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LifetimeCurveError {
    #[error("expected 1 to {MAX_KEYS} lifetime curve keys, got {0}")]
    KeyCount(usize),
    #[error("lifetime curve key {index} must increase within 0..=1")]
    KeyTime { index: usize },
}

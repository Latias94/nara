use nara_core::{Color, Vec4};

const MAX_KEYS: usize = 16;

/// A piecewise linear curve over normalized lifetime, with at most 16 keys.
#[derive(Clone, Debug, PartialEq)]
pub struct LifetimeCurve<T> {
    keys: Box<[(f32, T)]>,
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
        Ok(Self { keys: keys.into() })
    }

    #[must_use]
    pub fn constant(value: T) -> Self {
        Self {
            keys: Box::new([(0.0, value)]),
        }
    }

    #[must_use]
    pub fn linear(start: T, end: T) -> Self {
        Self {
            keys: Box::new([(0.0, start), (1.0, end)]),
        }
    }

    fn interpolate(&self, age: f32, lerp: impl FnOnce(T, T, f32) -> T) -> T {
        let after = self.keys.partition_point(|(time, _)| *time < age);
        if after == 0 {
            return self.keys[0].1;
        }
        if after == self.keys.len() {
            return self.keys[after - 1].1;
        }
        let (start, a) = self.keys[after - 1];
        let (end, b) = self.keys[after];
        lerp(a, b, (age - start) / (end - start))
    }
}

impl LifetimeCurve<f32> {
    #[must_use]
    pub fn sample(&self, age: f32) -> f32 {
        self.interpolate(age, |a, b, t| a * (1.0 - t) + b * t)
    }
}

impl LifetimeCurve<Color> {
    #[must_use]
    pub fn sample(&self, age: f32) -> Color {
        self.interpolate(age, |a, b, t| {
            let a = Vec4::new(a.r, a.g, a.b, a.a);
            let b = Vec4::new(b.r, b.g, b.b, b.a);
            let [r, g, b, a] = a.lerp(b, t).to_array();
            Color::rgba(r, g, b, a)
        })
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

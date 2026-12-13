use std::{collections::VecDeque, num::NonZeroUsize};

use nara_core::{Quat, Vec2, Vec3};

use crate::{NetError, NetTick};

pub trait Interpolate: Clone {
    /// Blends toward `other`. A factor above one extrapolates along the last segment.
    fn interpolate(&self, other: &Self, factor: f64) -> Self;
}

impl Interpolate for f64 {
    fn interpolate(&self, other: &Self, factor: f64) -> Self {
        if factor == 0.0 {
            *self
        } else if factor == 1.0 {
            *other
        } else if (0.0..1.0).contains(&factor)
            || self.is_sign_positive() != other.is_sign_positive()
        {
            (1.0 - factor) * self + factor * other
        } else {
            self + (other - self) * factor
        }
    }
}

impl Interpolate for f32 {
    fn interpolate(&self, other: &Self, factor: f64) -> Self {
        f64::from(*self).interpolate(&f64::from(*other), factor) as f32
    }
}

impl Interpolate for Vec2 {
    fn interpolate(&self, other: &Self, factor: f64) -> Self {
        Self::new(
            self.x.interpolate(&other.x, factor),
            self.y.interpolate(&other.y, factor),
        )
    }
}

impl Interpolate for Vec3 {
    fn interpolate(&self, other: &Self, factor: f64) -> Self {
        Self::new(
            self.x.interpolate(&other.x, factor),
            self.y.interpolate(&other.y, factor),
            self.z.interpolate(&other.z, factor),
        )
    }
}

impl Interpolate for Quat {
    fn interpolate(&self, other: &Self, factor: f64) -> Self {
        if factor == 0.0 {
            *self
        } else if factor == 1.0 {
            *other
        } else {
            self.slerp(*other, factor as f32).normalize()
        }
    }
}

/// Tick-ordered sample history. Callers supply render time in fractional server ticks.
pub struct InterpolationBuffer<T> {
    samples: VecDeque<(NetTick, T)>,
    capacity: NonZeroUsize,
    delay_ticks: f64,
    max_extrapolation_ticks: f64,
}

impl<T> InterpolationBuffer<T> {
    pub fn new(
        capacity: NonZeroUsize,
        delay_ticks: f64,
        max_extrapolation_ticks: f64,
    ) -> Result<Self, NetError> {
        if !delay_ticks.is_finite()
            || delay_ticks < 0.0
            || !max_extrapolation_ticks.is_finite()
            || max_extrapolation_ticks < 0.0
        {
            return Err(NetError::InvalidConfig(
                "interpolation delay and extrapolation must be finite and nonnegative",
            ));
        }
        Ok(Self {
            samples: VecDeque::new(),
            capacity,
            delay_ticks,
            max_extrapolation_ticks,
        })
    }

    /// Replaces a repeated tick and accepts late samples within the retained history.
    pub fn push(&mut self, tick: NetTick, value: T) {
        match self.samples.binary_search_by_key(&tick, |sample| sample.0) {
            Ok(index) => self.samples[index].1 = value,
            Err(index) => self.samples.insert(index, (tick, value)),
        }
        if self.samples.len() > self.capacity.get() {
            self.samples.pop_front();
        }
    }

    /// Clears temporal history after a teleport or entity generation change.
    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

impl<T: Interpolate> InterpolationBuffer<T> {
    pub fn sample(&self, render_time: f64) -> Option<T> {
        if !render_time.is_finite() {
            return None;
        }
        let tick = render_time - self.delay_ticks;
        if tick < 0.0 {
            return self.samples.front().map(|sample| sample.1.clone());
        }
        let whole_tick = tick.floor() as u64;
        let upper = self
            .samples
            .partition_point(|sample| sample.0.0 <= whole_tick);
        if upper == 0 || self.samples.len() == 1 {
            return self.samples.front().map(|sample| sample.1.clone());
        }
        let index = upper.min(self.samples.len() - 1);
        let (a, from) = &self.samples[index - 1];
        let (b, to) = &self.samples[index];
        let span = (b.0 - a.0) as f64;
        let elapsed = (whole_tick - a.0) as f64 + tick.fract();
        let elapsed = elapsed.min(span + self.max_extrapolation_ticks);
        Some(from.interpolate(to, elapsed / span))
    }
}

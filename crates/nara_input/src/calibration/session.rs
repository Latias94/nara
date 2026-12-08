use nara_core::Vec2;

use super::{CalibrationError, StickCalibration, center_stick, clamp_center};

/// Estimates a stick response from stationary samples and a sweep around its full travel.
#[derive(Debug, Default)]
pub struct StickCalibrationSession {
    neutral: Vec<Vec2>,
    range: Vec<Vec2>,
}

impl StickCalibrationSession {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            neutral: Vec::new(),
            range: Vec::new(),
        }
    }

    /// Records a finite normalized sample while the stick is at rest.
    pub fn record_neutral(&mut self, sample: Vec2) {
        if is_normalized(sample) {
            self.neutral.push(sample);
        }
    }

    /// Records a finite normalized sample as the player sweeps the outer limits of the stick.
    pub fn record_range(&mut self, sample: Vec2) {
        if is_normalized(sample) {
            self.range.push(sample);
        }
    }

    #[must_use]
    pub fn neutral_sample_count(&self) -> usize {
        self.neutral.len()
    }

    #[must_use]
    pub fn range_sample_count(&self) -> usize {
        self.range.len()
    }

    /// Uses the neutral median as center, adds a margin above measured jitter, and estimates
    /// outer travel from the upper range samples. The session can accept more samples afterward.
    pub fn finish(&self) -> Result<StickCalibration, CalibrationError> {
        if self.neutral.is_empty() {
            return Err(CalibrationError::MissingNeutralSamples);
        }
        if self.range.is_empty() {
            return Err(CalibrationError::MissingRangeSamples);
        }
        let center_bias = clamp_center(Vec2::new(
            median(self.neutral.iter().map(|sample| sample.x).collect()),
            median(self.neutral.iter().map(|sample| sample.y).collect()),
        ));
        let radii = |samples: &[Vec2]| {
            samples
                .iter()
                .map(|&raw| center_stick(raw, center_bias).length())
                .collect()
        };
        let inner_deadzone = percentile(radii(&self.neutral), 0.95) + 0.02;
        let outer_deadzone = percentile(radii(&self.range), 0.90).min(1.0);
        if inner_deadzone >= outer_deadzone {
            return Err(CalibrationError::InsufficientRange);
        }
        Ok(StickCalibration {
            center_bias,
            inner_deadzone,
            outer_deadzone,
            ..StickCalibration::default()
        })
    }
}

fn is_normalized(sample: Vec2) -> bool {
    sample.is_finite() && sample.abs().max_element() <= 1.0
}

fn median(mut values: Vec<f32>) -> f32 {
    values.sort_unstable_by(f32::total_cmp);
    (values[(values.len() - 1) / 2] + values[values.len() / 2]) * 0.5
}

fn percentile(mut values: Vec<f32>, fraction: f64) -> f32 {
    values.sort_unstable_by(f32::total_cmp);
    // Use the lower rank so a single extreme sample cannot select the upper endpoint.
    values[((values.len() - 1) as f64 * fraction) as usize]
}

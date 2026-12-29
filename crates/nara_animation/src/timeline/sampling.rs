use super::{TimelineInterpolation, TimelineKeyframe};
use crate::{KeyframeValue, clip::cubic_sample};
use std::borrow::Cow;

pub(super) fn sample_keyframes(keys: &[TimelineKeyframe], time: f64) -> Cow<'_, KeyframeValue> {
    sample_at(keys, time, f64::from, 1.0)
}

pub(super) fn sample_at<T: SampleTime>(
    keys: &[TimelineKeyframe],
    time: T,
    key_time: impl Fn(f32) -> T,
    seconds_per_unit: f64,
) -> Cow<'_, KeyframeValue> {
    let upper = keys.partition_point(|key| key_time(key.time_secs) <= time);
    let start = &keys[upper.saturating_sub(1)];
    let Some(end) = keys.get(upper) else {
        return Cow::Borrowed(&start.value);
    };
    let start_time = key_time(start.time_secs);
    if time <= start_time
        || matches!(
            start.value,
            KeyframeValue::Bool(_) | KeyframeValue::I64(_) | KeyframeValue::String(_)
        )
    {
        return Cow::Borrowed(&start.value);
    }
    let span = (key_time(end.time_secs) - start_time).units();
    let progress = (time - start_time).units() / span;
    let seconds = span * seconds_per_unit;
    match &start.interpolation {
        TimelineInterpolation::Step => Cow::Borrowed(&start.value),
        TimelineInterpolation::Linear => start.value.interpolate(&end.value, progress as f32),
        TimelineInterpolation::CubicBezier { x1, y1, x2, y2 } => start.value.interpolate_unclamped(
            &end.value,
            bezier(
                progress,
                f64::from(*x1),
                f64::from(*y1),
                f64::from(*x2),
                f64::from(*y2),
            ) as f32,
        ),
        TimelineInterpolation::Hermite(tangents) => {
            let incoming = match &end.interpolation {
                TimelineInterpolation::Hermite(next) => Some(&next.incoming),
                _ => None,
            };
            cubic_sample(
                &start.value,
                &end.value,
                &tangents.outgoing,
                incoming,
                progress,
                seconds,
            )
            .map_or_else(
                || start.value.interpolate(&end.value, progress as f32),
                Cow::Owned,
            )
        }
    }
}

pub(super) trait SampleTime: Copy + PartialOrd + std::ops::Sub<Output = Self> {
    fn units(self) -> f64;
}
impl SampleTime for f64 {
    fn units(self) -> f64 {
        self
    }
}
impl SampleTime for u64 {
    fn units(self) -> f64 {
        self as f64
    }
}

fn bezier(progress: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    let at = |t: f64, a, b| t * (3.0 * (1.0 - t) * ((1.0 - t) * a + t * b) + t * t);
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..32 {
        let mid = f64::midpoint(low, high);
        if at(mid, x1, x2) < progress {
            low = mid;
        } else {
            high = mid;
        }
    }
    at(f64::midpoint(low, high), y1, y2)
}

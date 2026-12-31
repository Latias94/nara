//! On-demand health readings. No sample history or provider registration is implicit.
use crate::Measurement::{self, Measured};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum HealthPressureLevel {
    Nominal,
    Elevated,
    Critical,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum HealthResolutionTimingSource {
    GpuTimestamp,
    CompletionEstimate,
    Unavailable,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum HealthGpuBreakerState {
    Healthy,
    Degraded,
    Open,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, rename_all = "snake_case")
)]
pub struct EngineHealthSnapshot {
    pub cpu_pressure: Measurement<HealthPressureLevel>,
    pub gpu_pressure: Measurement<HealthPressureLevel>,
    pub drs_scale_bps: Measurement<u16>,
    pub drs_timing_source: Measurement<HealthResolutionTimingSource>,
    pub frames_in_flight: Measurement<u32>,
    pub frame_limit: Measurement<u32>,
    pub device_losses: Measurement<u64>,
    pub device_recoveries: Measurement<u64>,
    pub recent_device_losses: Measurement<u32>,
    pub gpu_breaker: Measurement<HealthGpuBreakerState>,
    pub io_queued: Measurement<u32>,
    pub io_in_flight: Measurement<u32>,
    pub io_rejected: Measurement<u64>,
    pub storage_free_bytes: Measurement<u64>,
    pub storage_quota_failures: Measurement<u64>,
    pub audio_underruns: Measurement<u64>,
    pub audio_reopens: Measurement<u64>,
    pub audio_reopen_failures: Measurement<u64>,
}
// Typed writers let a host translate its own enums without relying on ordinal values.
macro_rules! health_states {
    ($state:ident, $($method:ident => $variant:ident, $label:literal);+) => {
        impl Measurement<$state> {
            $(pub fn $method(&mut self) { *self = Measured($state::$variant); })+
        }
        impl std::fmt::Display for $state {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(match self { $(Self::$variant => $label,)+ })
            }
        }
    };
}
health_states!(HealthPressureLevel, set_nominal => Nominal, "Nominal"; set_elevated => Elevated, "Elevated"; set_critical => Critical, "Critical");
health_states!(HealthGpuBreakerState, set_healthy => Healthy, "Healthy"; set_degraded => Degraded, "Degraded"; set_open => Open, "Open");
health_states!(HealthResolutionTimingSource, set_timestamp => GpuTimestamp, "GPU timestamp"; set_estimate => CompletionEstimate, "estimate"; set_unavailable => Unavailable, "no timing");

impl EngineHealthSnapshot {
    pub fn set_drs_scale(&mut self, scale: f32) {
        self.drs_scale_bps = if scale > 0.0 && scale <= 1.0 {
            Measured((scale * 10_000.0).round() as u16)
        } else {
            Measurement::Unavailable(crate::ReasonCode::InvalidSample)
        };
    }

    pub fn set_io(&mut self, queued: usize, in_flight: usize, rejected: u64) {
        let count = |n| {
            u32::try_from(n)
                .map(Measured)
                .unwrap_or(Measurement::Overflowed(crate::ReasonCode::InvalidSample))
        };
        self.io_queued = count(queued);
        self.io_in_flight = count(in_flight);
        self.io_rejected = Measured(rejected);
    }

    pub fn set_audio(
        &mut self,
        underruns: Option<u64>,
        reopens: Option<u64>,
        failures: Option<u64>,
    ) {
        self.audio_underruns = underruns.map(Measured).unwrap_or_default();
        self.audio_reopens = reopens.map(Measured).unwrap_or_default();
        self.audio_reopen_failures = failures.map(Measured).unwrap_or_default();
    }

    pub fn set_storage(&mut self, free_bytes: Option<u64>, quota_failures: Option<u64>) {
        self.storage_free_bytes = free_bytes.map(Measured).unwrap_or_default();
        self.storage_quota_failures = quota_failures.map(Measured).unwrap_or_default();
    }

    pub fn set_pacing(&mut self, in_flight: u32, limit: u32) {
        self.frames_in_flight = Measured(in_flight);
        self.frame_limit = Measured(limit);
    }

    pub fn set_device_counts(&mut self, losses: u64, recoveries: u64, recent: u32) {
        self.device_losses = Measured(losses);
        self.device_recoveries = Measured(recoveries);
        self.recent_device_losses = Measured(recent);
    }
}

/// Limits are inclusive. A requested limit without any valid readings fails closed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
pub struct HealthBudget {
    pub max_device_losses: Option<u64>,
    pub max_audio_underruns: Option<u64>,
    pub max_audio_reopen_failures: Option<u64>,
    pub max_io_rejected: Option<u64>,
    pub max_storage_quota_failures: Option<u64>,
    pub max_io_queued: Option<u32>,
    pub max_saturated_frames: Option<u64>,
    pub min_drs_scale_bps: Option<u16>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthBudgetFailure {
    BreakerOpen,
    DeviceLosses,
    AudioUnderruns,
    AudioReopenFailures,
    IoRejected,
    QuotaFailures,
    IoQueued,
    SaturatedFrames,
    DrsScale,
}
impl HealthBudgetFailure {
    pub const fn code(self) -> &'static str {
        match self {
            Self::BreakerOpen => "gpu_breaker",
            Self::DeviceLosses => "device_losses",
            Self::AudioUnderruns => "audio_underruns",
            Self::AudioReopenFailures => "audio_reopen_failures",
            Self::IoRejected => "io_rejected",
            Self::QuotaFailures => "storage_quota_failures",
            Self::IoQueued => "io_queued",
            Self::SaturatedFrames => "saturated_frames",
            Self::DrsScale => "drs_scale_bps",
        }
    }
}

impl std::fmt::Display for HealthBudgetFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?} ({})", self.code())
    }
}

#[derive(Default)]
struct Counter {
    previous: Option<u64>,
    delta: Option<u64>,
}
impl Counter {
    fn observe(&mut self, sample: Measurement<u64>) {
        let Measured(value) = sample else {
            self.previous = None;
            return;
        };
        if let Some(old) = self.previous.replace(value)
            && let Some(step) = value.checked_sub(old)
        {
            self.delta = Some(self.delta.unwrap_or_default().saturating_add(step));
        }
    }
}
/// Each adjacent pair of valid cumulative readings contributes its increment.
/// A decrease establishes a fresh baseline. Missing samples break the interval.
pub fn evaluate_health_budget(
    window: &[EngineHealthSnapshot],
    budget: &HealthBudget,
) -> Result<(), HealthBudgetFailure> {
    use HealthBudgetFailure::*;
    let mut counters: [Counter; 5] = Default::default();
    let mut peak = None;
    let mut scale = None;
    let mut saturated = None;
    for sample in window {
        if sample.gpu_breaker == Measured(HealthGpuBreakerState::Open) {
            return Err(BreakerOpen);
        }
        for (counter, value) in counters.iter_mut().zip([
            sample.device_losses,
            sample.audio_underruns,
            sample.audio_reopen_failures,
            sample.io_rejected,
            sample.storage_quota_failures,
        ]) {
            counter.observe(value);
        }
        if let Measured(n) = sample.io_queued {
            peak = Some(n.max(peak.unwrap_or_default()));
        }
        if let Measured(n) = sample.drs_scale_bps {
            scale = Some(n.min(scale.unwrap_or(u16::MAX)));
        }
        if let (Measured(n), Measured(limit)) = (sample.frames_in_flight, sample.frame_limit)
            && limit != 0
        {
            saturated = Some(
                saturated
                    .unwrap_or(0u64)
                    .saturating_add(u64::from(n >= limit)),
            );
        }
    }
    for (counter, (limit, failure)) in counters.iter().zip([
        (budget.max_device_losses, DeviceLosses),
        (budget.max_audio_underruns, AudioUnderruns),
        (budget.max_audio_reopen_failures, AudioReopenFailures),
        (budget.max_io_rejected, IoRejected),
        (budget.max_storage_quota_failures, QuotaFailures),
    ]) {
        if limit.is_some_and(|max| counter.delta.is_none_or(|n| n > max)) {
            return Err(failure);
        }
    }
    if budget
        .max_io_queued
        .is_some_and(|max| peak.is_none_or(|n| n > max))
    {
        return Err(IoQueued);
    }
    if budget
        .max_saturated_frames
        .is_some_and(|max| saturated.is_none_or(|n| n > max))
    {
        return Err(SaturatedFrames);
    }
    if budget
        .min_drs_scale_bps
        .is_some_and(|min| scale.is_none_or(|n| n < min))
    {
        return Err(DrsScale);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use HealthBudgetFailure::*;
    fn sample(n: u64) -> EngineHealthSnapshot {
        EngineHealthSnapshot {
            cpu_pressure: Measured(HealthPressureLevel::Elevated),
            gpu_pressure: Measured(HealthPressureLevel::Nominal),
            drs_scale_bps: Measured(7500),
            drs_timing_source: Measured(HealthResolutionTimingSource::CompletionEstimate),
            frames_in_flight: Measured(2),
            frame_limit: Measured(2),
            device_losses: Measured(n),
            device_recoveries: Measured(n),
            recent_device_losses: Measured(1),
            gpu_breaker: Measured(HealthGpuBreakerState::Degraded),
            io_queued: Measured(3),
            io_in_flight: Measured(1),
            io_rejected: Measured(n),
            storage_free_bytes: Measured(123),
            storage_quota_failures: Measured(n),
            audio_underruns: Measured(n),
            audio_reopens: Measured(n),
            audio_reopen_failures: Measured(n),
        }
    }
    #[test]
    fn t01_missing() {
        assert_eq!(
            EngineHealthSnapshot::default().gpu_breaker,
            Measurement::Unavailable(crate::ReasonCode::MissingProvider)
        );
    }
    #[cfg(feature = "chrome")]
    #[test]
    fn t02_full_roundtrip() {
        let s = sample(13);
        assert_eq!(
            serde_json::from_value::<EngineHealthSnapshot>(serde_json::to_value(s).unwrap())
                .unwrap(),
            s
        );
    }
    #[cfg(feature = "chrome")]
    #[test]
    fn t03_partial() {
        let s: EngineHealthSnapshot =
            serde_json::from_value(serde_json::json!({"io_queued":{"measured":0}})).unwrap();
        assert_eq!(
            s,
            EngineHealthSnapshot {
                io_queued: Measured(0),
                ..Default::default()
            }
        );
    }
    #[test]
    fn t04_empty_budget() {
        assert_eq!(evaluate_health_budget(&[], &Default::default()), Ok(()));
    }
    #[test]
    fn t05_disabled() {
        let mut s = sample(0);
        s.audio_underruns = Measurement::Disabled;
        assert_ne!(s.audio_underruns, Measurement::default());
    }
    #[test]
    fn t06_estimate_is_distinct() {
        assert_ne!(
            sample(0).drs_timing_source,
            Measured(HealthResolutionTimingSource::GpuTimestamp)
        );
    }
    #[cfg(feature = "chrome")]
    #[test]
    fn t07_scale() {
        assert_eq!(
            serde_json::to_value(sample(1)).unwrap()["drs_scale_bps"]["measured"],
            7500
        );
    }
    #[test]
    fn t08_lifetime() {
        let b = HealthBudget {
            max_device_losses: Some(1),
            ..Default::default()
        };
        assert_eq!(
            evaluate_health_budget(&[sample(100), sample(101)], &b),
            Ok(())
        );
        assert_eq!(
            evaluate_health_budget(&[sample(100), sample(102)], &b),
            Err(DeviceLosses)
        );
    }
    #[test]
    fn t09_zero() {
        let b = HealthBudget {
            max_audio_underruns: Some(0),
            ..Default::default()
        };
        assert_eq!(evaluate_health_budget(&[sample(0); 2], &b), Ok(()));
        assert_eq!(
            evaluate_health_budget(&[Default::default(); 2], &b),
            Err(AudioUnderruns)
        );
    }
    #[test]
    fn t10_no_io_provider() {
        let s = EngineHealthSnapshot::default();
        assert_eq!(s.storage_free_bytes, Measurement::default());
        assert_eq!(
            evaluate_health_budget(
                &[s],
                &HealthBudget {
                    max_io_queued: Some(0),
                    ..Default::default()
                }
            ),
            Err(IoQueued)
        );
    }
    #[test]
    fn t11_open() {
        let mut w = [sample(0); 3];
        w[1].gpu_breaker = Measured(HealthGpuBreakerState::Open);
        assert_eq!(
            evaluate_health_budget(&w, &Default::default()),
            Err(BreakerOpen)
        );
    }
    #[test]
    fn t12_reset() {
        let b = HealthBudget {
            max_storage_quota_failures: Some(2),
            ..Default::default()
        };
        let mut w = [
            sample(u64::MAX - 1),
            sample(u64::MAX),
            sample(10),
            sample(11),
        ];
        assert_eq!(evaluate_health_budget(&w, &b), Ok(()));
        w[3] = sample(12);
        assert_eq!(evaluate_health_budget(&w, &b), Err(QuotaFailures));
    }
    #[test]
    fn t13_inline() {
        fn copy<T: Copy>() {}
        copy::<EngineHealthSnapshot>();
        assert!(!std::mem::needs_drop::<EngineHealthSnapshot>());
        assert!(size_of::<EngineHealthSnapshot>() <= 256);
    }
    #[test]
    fn t14_saturation() {
        assert_eq!(
            evaluate_health_budget(
                &[sample(0); 3],
                &HealthBudget {
                    max_saturated_frames: Some(2),
                    ..Default::default()
                }
            ),
            Err(SaturatedFrames)
        );
    }
}

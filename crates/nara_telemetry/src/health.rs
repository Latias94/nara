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
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub cpu_pressure: Measurement<HealthPressureLevel>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub gpu_pressure: Measurement<HealthPressureLevel>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub drs_scale_bps: Measurement<u16>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub drs_timing_source: Measurement<HealthResolutionTimingSource>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub frames_in_flight: Measurement<u32>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub frame_limit: Measurement<u32>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub device_losses: Measurement<u64>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub device_recoveries: Measurement<u64>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub recent_device_losses: Measurement<u32>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub gpu_breaker: Measurement<HealthGpuBreakerState>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub io_queued: Measurement<u32>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub io_in_flight: Measurement<u32>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub io_rejected: Measurement<u64>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub storage_free_bytes: Measurement<u64>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub storage_quota_failures: Measurement<u64>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub audio_underruns: Measurement<u64>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
    pub audio_reopens: Measurement<u64>,
    #[cfg_attr(
        feature = "serde",
        serde(skip_serializing_if = "Measurement::is_missing_provider")
    )]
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

impl<T> Measurement<T> {
    pub fn is_missing_provider(&self) -> bool {
        matches!(self, Self::Unavailable(crate::ReasonCode::MissingProvider))
    }
    pub fn backfill(&mut self, reading: Self) {
        if self.is_missing_provider() {
            *self = reading;
        }
    }
}

impl EngineHealthSnapshot {
    pub fn validate(&self) -> Result<(), &'static str> {
        if matches!(self.drs_scale_bps, Measured(0 | 10001..)) {
            return Err("drs_scale_bps must be in 1..=10000");
        }
        if self.frame_limit == Measured(0) {
            return Err("frame_limit must be positive");
        }
        Ok(())
    }

    /// Retain only host-owned readings when sampling independently changing providers.
    pub fn with_live_providers(&self, live: Self) -> Self {
        Self {
            gpu_pressure: self.gpu_pressure,
            drs_scale_bps: self.drs_scale_bps,
            drs_timing_source: self.drs_timing_source,
            frames_in_flight: self.frames_in_flight,
            frame_limit: self.frame_limit,
            device_losses: self.device_losses,
            device_recoveries: self.device_recoveries,
            recent_device_losses: self.recent_device_losses,
            gpu_breaker: self.gpu_breaker,
            ..live
        }
    }

    pub fn invalidate_gpu(&mut self) {
        self.gpu_pressure = Default::default();
        self.drs_scale_bps = Default::default();
        self.drs_timing_source = Default::default();
        self.frames_in_flight = Default::default();
        self.frame_limit = Default::default();
    }

    pub fn backfill_io(&mut self, queued: usize, in_flight: usize, rejected: u64) {
        let mut io = Self::default();
        io.set_io(queued, in_flight, rejected);
        self.io_queued.backfill(io.io_queued);
        self.io_in_flight.backfill(io.io_in_flight);
        self.io_rejected.backfill(io.io_rejected);
    }
    pub fn backfill_audio(
        &mut self,
        underruns: Option<u64>,
        reopens: Option<u64>,
        failures: Option<u64>,
    ) {
        self.audio_underruns
            .backfill(underruns.map(Measured).unwrap_or_default());
        self.audio_reopens
            .backfill(reopens.map(Measured).unwrap_or_default());
        self.audio_reopen_failures
            .backfill(failures.map(Measured).unwrap_or_default());
    }

    pub fn set_drs_scale(&mut self, scale: f32) {
        self.drs_scale_bps = if (scale * 10_000.0).round() >= 1.0 && scale <= 1.0 {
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
        self.frame_limit = if limit == 0 {
            Measurement::Unavailable(crate::ReasonCode::InvalidSample)
        } else {
            Measured(limit)
        };
    }

    pub fn set_device_counts(&mut self, losses: u64, recoveries: u64, recent: u32) {
        self.device_losses = Measured(losses);
        self.device_recoveries = Measured(recoveries);
        self.recent_device_losses = Measured(recent);
    }
}

/// The newest lifecycle event supersedes its frame-ingress mirror. A later
/// service write can raise or lower the steady level until the next event.
#[derive(Debug)]
pub struct PressureCursor<W, L>(std::sync::Mutex<Option<PressureObservation<W, L>>>);
#[derive(Debug)]
struct PressureObservation<W, L> {
    revision: u64,
    world: W,
    serial: u64,
    service: Option<(L, u32)>,
    level: Option<L>,
}
impl<W, L> Default for PressureCursor<W, L> {
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<W: Eq, L: Copy + Eq> PressureCursor<W, L> {
    pub fn observe(
        &self,
        world: W,
        service: Option<(L, u32)>,
        events: impl FnOnce(u64) -> (u64, Option<L>),
    ) -> Option<L> {
        let lock = || {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let (revision, last) = {
            let state = lock();
            let old = state.as_ref().filter(|s| s.world == world);
            (
                state.as_ref().map_or(0, |s| s.revision),
                old.map_or(0, |s| s.serial),
            )
        };
        let (serial, event) = events(last);
        let mut state = lock();
        let old = state.as_ref().filter(|s| s.world == world);
        // An overlapping observation may already have committed a newer cursor.
        if let Some(current) = state.as_ref()
            && current.revision != revision
        {
            if current.world != world {
                return current.level;
            }
            if current.serial >= serial {
                return current.level;
            }
        }
        let level = if serial != last && event.is_some() {
            event
        } else if let Some(old) = old
            && serial != 0
            && service == old.service
        {
            old.level
        } else {
            service.map(|s| s.0).or(event)
        };
        let revision = state.as_ref().map_or(1, |s| s.revision.wrapping_add(1));
        *state = Some(PressureObservation {
            revision,
            world,
            serial,
            service,
            level,
        });
        level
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
    #[cfg_attr(feature = "serde", serde(deserialize_with = "deserialize_drs_scale"))]
    pub min_drs_scale_bps: Option<u16>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthMetric {
    GpuBreaker,
    DeviceLosses,
    AudioUnderruns,
    AudioReopenFailures,
    IoRejected,
    QuotaFailures,
    IoQueued,
    SaturatedFrames,
    DrsScale,
}
impl HealthMetric {
    pub const fn code(self) -> &'static str {
        match self {
            Self::GpuBreaker => "gpu_breaker",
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

impl std::fmt::Display for HealthMetric {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?} ({})", self.code())
    }
}

#[cfg(feature = "serde")]
fn deserialize_drs_scale<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    let value = <Option<u16> as serde::Deserialize>::deserialize(d)?;
    HealthBudget {
        min_drs_scale_bps: value,
        ..Default::default()
    }
    .validate()
    .map_err(serde::de::Error::custom)?;
    Ok(value)
}

impl HealthBudget {
    pub fn validate(&self) -> Result<(), &'static str> {
        if matches!(self.min_drs_scale_bps, Some(0 | 10001..)) {
            return Err("min_drs_scale_bps must be in 1..=10000");
        }
        Ok(())
    }
    pub fn merge(&self, override_budget: &Self) -> Self {
        Self {
            max_device_losses: override_budget.max_device_losses.or(self.max_device_losses),
            max_audio_underruns: override_budget
                .max_audio_underruns
                .or(self.max_audio_underruns),
            max_audio_reopen_failures: override_budget
                .max_audio_reopen_failures
                .or(self.max_audio_reopen_failures),
            max_io_rejected: override_budget.max_io_rejected.or(self.max_io_rejected),
            max_storage_quota_failures: override_budget
                .max_storage_quota_failures
                .or(self.max_storage_quota_failures),
            max_io_queued: override_budget.max_io_queued.or(self.max_io_queued),
            max_saturated_frames: override_budget
                .max_saturated_frames
                .or(self.max_saturated_frames),
            min_drs_scale_bps: override_budget.min_drs_scale_bps.or(self.min_drs_scale_bps),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename_all = "snake_case")
)]
pub enum HealthOutcome {
    Passed,
    InsufficientEvidence,
    Exceeded,
    BreakerOpen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HealthCheck {
    pub metric: HealthMetric,
    pub observed: Option<u64>,
    pub valid_samples: usize,
    pub limit: u64,
    pub outcome: HealthOutcome,
}

#[derive(Default)]
struct Counter {
    valid: usize,
    previous: Option<u64>,
    delta: Option<u64>,
}
impl Counter {
    fn observe(&mut self, sample: Measurement<u64>) {
        let Measured(value) = sample else {
            self.previous = None;
            return;
        };
        self.valid += 1;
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
) -> Result<Vec<HealthCheck>, &'static str> {
    use HealthMetric::*;
    budget.validate()?;
    let mut counters: [Counter; 5] = Default::default();
    let mut peak = None;
    let mut scale = None;
    let mut saturated = None;
    let (mut queue_count, mut scale_count, mut pacing_count, mut breaker_count) = (0, 0, 0, 0);
    let mut open = false;
    for sample in window {
        sample.validate()?;
        if let Measured(breaker) = sample.gpu_breaker {
            breaker_count += 1;
            open |= breaker == HealthGpuBreakerState::Open;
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
            queue_count += 1;
            peak = Some(n.max(peak.unwrap_or_default()));
        }
        if let Measured(n) = sample.drs_scale_bps {
            scale_count += 1;
            scale = Some(n.min(scale.unwrap_or(u16::MAX)));
        }
        if let (Measured(n), Measured(limit)) = (sample.frames_in_flight, sample.frame_limit) {
            pacing_count += 1;
            saturated = Some(
                saturated
                    .unwrap_or(0u64)
                    .saturating_add(u64::from(n >= limit)),
            );
        }
    }
    let mut checks = Vec::new();
    // The implicit breaker gate measures whether the window contained an open breaker.
    if breaker_count > 0 || (window.is_empty() && *budget == HealthBudget::default()) {
        checks.push(HealthCheck {
            metric: GpuBreaker,
            observed: (breaker_count > 0).then_some(u64::from(open)),
            valid_samples: breaker_count,
            limit: 0,
            outcome: if open {
                HealthOutcome::BreakerOpen
            } else if breaker_count == 0 {
                HealthOutcome::InsufficientEvidence
            } else {
                HealthOutcome::Passed
            },
        });
    }
    let mut check = |metric, observed, valid_samples, limit: Option<u64>| {
        if let Some(limit) = limit {
            let outcome = match observed {
                None => HealthOutcome::InsufficientEvidence,
                Some(n) if metric == DrsScale && n < limit => HealthOutcome::Exceeded,
                Some(n) if metric != DrsScale && n > limit => HealthOutcome::Exceeded,
                Some(_) => HealthOutcome::Passed,
            };
            checks.push(HealthCheck {
                metric,
                observed,
                valid_samples,
                limit,
                outcome,
            });
        }
    };
    for (counter, (limit, metric)) in counters.iter().zip([
        (budget.max_device_losses, DeviceLosses),
        (budget.max_audio_underruns, AudioUnderruns),
        (budget.max_audio_reopen_failures, AudioReopenFailures),
        (budget.max_io_rejected, IoRejected),
        (budget.max_storage_quota_failures, QuotaFailures),
    ]) {
        check(metric, counter.delta, counter.valid, limit);
    }
    check(
        IoQueued,
        peak.map(u64::from),
        queue_count,
        budget.max_io_queued.map(u64::from),
    );
    check(
        SaturatedFrames,
        saturated,
        pacing_count,
        budget.max_saturated_frames,
    );
    check(
        DrsScale,
        scale.map(u64::from),
        scale_count,
        budget.min_drs_scale_bps.map(u64::from),
    );
    Ok(checks)
}
#[cfg(test)]
mod tests {
    use super::*;
    use HealthMetric::*;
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
    fn invalid_values_and_insufficient_windows() {
        let mut s = sample(1);
        for n in [0, 10001, u16::MAX] {
            s.drs_scale_bps = Measured(n);
            assert!(evaluate_health_budget(&[s], &HealthBudget::default()).is_err());
            assert!(
                evaluate_health_budget(
                    &[],
                    &HealthBudget {
                        min_drs_scale_bps: Some(n),
                        ..Default::default()
                    }
                )
                .is_err()
            );
        }
        s = sample(1);
        s.frame_limit = Measured(0);
        assert!(s.validate().is_err());
        let b = HealthBudget {
            max_device_losses: Some(0),
            ..Default::default()
        };
        for w in [vec![], vec![sample(0)], vec![Default::default(); 2]] {
            let c = *evaluate_health_budget(&w, &b).unwrap().last().unwrap();
            assert_eq!(c.outcome, HealthOutcome::InsufficientEvidence);
            assert_eq!(c.valid_samples, usize::from(w.len() == 1));
            assert_eq!(c.observed, None);
        }
    }
    #[cfg(feature = "chrome")]
    #[test]
    fn sparse_only_omits_missing_providers() {
        let s = EngineHealthSnapshot {
            gpu_breaker: Measured(HealthGpuBreakerState::Open),
            io_queued: Measurement::Disabled,
            ..Default::default()
        };
        let wire = serde_json::to_string(&s).unwrap();
        assert!(wire.len() < 80);
        assert_eq!(
            serde_json::from_str::<EngineHealthSnapshot>(&wire).unwrap(),
            s
        );
    }
    fn first_failure(w: &[EngineHealthSnapshot], b: &HealthBudget) -> Result<(), HealthMetric> {
        evaluate_health_budget(w, b)
            .unwrap()
            .into_iter()
            .find(|c| c.outcome != HealthOutcome::Passed)
            .map_or(Ok(()), |c| Err(c.metric))
    }
    #[test]
    fn partial_subsystem_readings_backfill_only_missing_fields() {
        let mut s = EngineHealthSnapshot {
            io_in_flight: Measurement::Disabled,
            io_rejected: Measured(9),
            audio_underruns: Measurement::Expired(crate::ReasonCode::EpochReplaced),
            audio_reopen_failures: Measurement::Unavailable(crate::ReasonCode::DeviceLost),
            ..Default::default()
        };
        s.backfill_io(2, 1, 0);
        s.backfill_audio(Some(4), Some(2), Some(1));
        assert_eq!(s.io_queued, Measured(2));
        assert_eq!(s.io_in_flight, Measurement::Disabled);
        assert_eq!(s.io_rejected, Measured(9));
        assert_eq!(
            s.audio_underruns,
            Measurement::Expired(crate::ReasonCode::EpochReplaced)
        );
        assert_eq!(s.audio_reopens, Measured(2));
        assert_eq!(
            s.audio_reopen_failures,
            Measurement::Unavailable(crate::ReasonCode::DeviceLost)
        );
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
        assert_eq!(first_failure(&[sample(100), sample(101)], &b), Ok(()));
        assert_eq!(
            first_failure(&[sample(100), sample(102)], &b),
            Err(DeviceLosses)
        );
    }
    #[test]
    fn t09_zero() {
        let b = HealthBudget {
            max_audio_underruns: Some(0),
            ..Default::default()
        };
        assert_eq!(first_failure(&[sample(0); 2], &b), Ok(()));
        assert_eq!(
            first_failure(&[Default::default(); 2], &b),
            Err(AudioUnderruns)
        );
    }
    #[test]
    fn t10_no_io_provider() {
        let s = EngineHealthSnapshot::default();
        assert_eq!(s.storage_free_bytes, Measurement::default());
        assert_eq!(
            first_failure(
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
        assert_eq!(first_failure(&w, &Default::default()), Err(GpuBreaker));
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
        assert_eq!(first_failure(&w, &b), Ok(()));
        w[3] = sample(12);
        assert_eq!(first_failure(&w, &b), Err(QuotaFailures));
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
            first_failure(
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

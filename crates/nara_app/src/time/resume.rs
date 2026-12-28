use nara_ecs::Resource;
use std::num::NonZeroU32;
use std::time::Duration;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResumeSimulationPolicy {
    #[default]
    Freeze,
    BoundedCatchUp,
    ExternalAuthoritativeTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub struct ResumeSimulationSettings {
    pub policy: ResumeSimulationPolicy,
    pub max_catch_up: Duration,
    pub max_steps: NonZeroU32,
}

impl Default for ResumeSimulationSettings {
    fn default() -> Self {
        Self {
            policy: ResumeSimulationPolicy::Freeze,
            max_catch_up: Duration::from_millis(50),
            max_steps: NonZeroU32::new(3).unwrap(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Resource)]
pub struct ResumeSimulationReport {
    pub resume_serial: u64,
    pub policy: ResumeSimulationPolicy,
    pub suspended_duration: Duration,
    pub admitted_virtual_delta: Duration,
    /// Wall time excluded before scaling.
    pub discarded_duration: Duration,
    /// Whole scaled time rejected by the local fixed-step budget.
    pub discarded_virtual_delta: Duration,
    pub awaiting_authority: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub enum SimulationAvailability {
    Active,
    UserPaused,
    Suspended,
    ResumePending,
    AwaitingAuthority,
    Closing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ResumeSimulationError {
    #[error("simulation is closing")]
    Closing,
    #[error("invalid simulation transition from {0:?}")]
    InvalidTransition(SimulationAvailability),
    #[error("resume serial is stale")]
    StaleSerial,
    #[error("resume serial exhausted")]
    SerialExhausted,
}

impl ResumeSimulationReport {
    pub(crate) fn admit(
        &mut self,
        resume: ResumeSimulationSettings,
        world: &nara_ecs::World,
        paused: bool,
    ) -> Result<super::FrameDrive, super::TimeFrameError> {
        use super::*;
        let settings = get::<RuntimeTimeSettings>(world)?;
        if self.policy != ResumeSimulationPolicy::BoundedCatchUp
            || paused
            || settings.time_scale == 0.0
        {
            return Ok(FrameDrive::DisplayBoundary { paused });
        }
        let fixed = get::<FixedTime>(world)?;
        let sample = self
            .suspended_duration
            .min(resume.max_catch_up)
            .min(settings.max_delta);
        let limit = resume.max_steps.get().min(fixed.max_steps_per_frame());
        let budget = fixed
            .timestep
            .checked_mul(limit)
            .unwrap_or(Duration::MAX)
            .saturating_sub(fixed.pending);
        let (candidate, fraction) = fixed
            .scaled_remainder
            .advance(sample, settings.time_scale)
            .ok_or(TimeFrameError::VirtualDeltaOverflow {
                clamped_real_delta: sample,
                time_scale: settings.time_scale,
            })?;
        let delta = candidate.min(budget);
        // Clipping at an integral boundary rejects the fractional tail as well.
        let remainder = if budget.is_zero() {
            fixed.scaled_remainder
        } else if candidate >= budget {
            ScaledTimeRemainder::ZERO
        } else {
            fraction
        };
        self.discarded_duration = self.suspended_duration - sample;
        self.discarded_virtual_delta = candidate - delta;
        self.admitted_virtual_delta = delta;
        Ok(FrameDrive::BoundedResume {
            delta,
            remainder,
            limit,
        })
    }
}

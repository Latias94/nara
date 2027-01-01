//! Portable scheduling phase and its original time-owner application.

use std::{num::NonZeroU32, time::Duration};

use nara_ecs::World;
use thiserror::Error;

use super::{
    FixedCatchUpPolicy, FixedFrame, FixedTime, FixedTimeError, FrameTime, RealTime, RenderTime,
    RuntimeFrameStatus, RuntimeTimeSettings, TimeFrameError, VirtualTime, duration_remainder, get,
};
use crate::{RuntimeFault, RuntimeState, ScaledTimeRemainder};

impl FrameTime {
    /// Checks an in-progress tick checkpoint without publishing clocks or running schedules.
    pub(crate) fn resume(
        world: &World,
        step: Duration,
        count: NonZeroU32,
    ) -> Result<Self, TimeFrameError> {
        let fixed = *get::<FixedTime>(world)?;
        let completed = fixed.steps_this_frame;
        let (timestep, available, exact_step) = match fixed.active_frame {
            Some(FixedFrame::Elapsed { admitted }) if completed > 0 => {
                (fixed.timestep, admitted.saturating_sub(completed), None)
            }
            Some(FixedFrame::Exact { step, count }) if completed > 0 => {
                (step, count.get().saturating_sub(completed), Some(step))
            }
            _ => return Err(FixedTimeError::NoActiveFixedFrame.into()),
        };
        let steps = count.get();
        if step != timestep || steps > available {
            return Err(FixedTimeError::InvalidFrameResume {
                steps,
                step,
                available,
                timestep,
            }
            .into());
        }
        let remaining = fixed.check_advance(step, steps)?;
        let real = *get::<RealTime>(world)?;
        let virtual_time = *get::<VirtualTime>(world)?;
        let settings = get::<RuntimeTimeSettings>(world)?;
        get::<RenderTime>(world)?;
        get::<RuntimeFrameStatus>(world)?;
        get::<crate::AppExitRequests>(world)?;
        if exact_step.is_some() {
            let spent = step * completed;
            if real.delta != spent
                || virtual_time.delta != spent
                || real.elapsed < spent
                || virtual_time.elapsed < spent
            {
                return Err(FixedTimeError::InvalidExactFrameClocks.into());
            }
            real.elapsed
                .checked_add(remaining)
                .ok_or(TimeFrameError::RealElapsedOverflow {
                    elapsed: real.elapsed,
                    delta: remaining,
                })?;
            virtual_time.elapsed.checked_add(remaining).ok_or(
                TimeFrameError::VirtualElapsedOverflow {
                    elapsed: virtual_time.elapsed,
                    delta: remaining,
                },
            )?;
        }
        Ok(Self {
            real,
            virtual_time,
            fixed,
            steps,
            paused: false,
            clamped: exact_step.is_none() && real.delta > settings.max_delta,
            exact_step,
            resuming: true,
            presentation: false,
            presentation_remainder: None,
        })
    }

    pub(crate) const fn next_fixed_tick(&self) -> u64 {
        self.fixed.tick + 1
    }
}

/// Fixed scheduling phase and policy, independently of a Runtime's identity or clock history.
/// For resuming a tick inside a frame, see [`crate::App::resume_fixed_frame`].
#[derive(Debug, Clone, Copy)]
pub struct RuntimeTimeContinuation {
    settings: RuntimeTimeSettings,
    timestep: Duration,
    max_steps_per_frame: u32,
    max_debt_steps: u32,
    catch_up_policy: FixedCatchUpPolicy,
    pending: Duration,
    unfinished: u32,
    scaled_remainder: ScaledTimeRemainder,
}

impl RuntimeTimeContinuation {
    /// Constructs a portable phase from validated policy and unconsumed virtual time.
    ///
    /// Only the fixed clock's configuration is read. Its ticks, elapsed time and frame fields
    /// are not copied. `pending` carries completed nanoseconds and `scaled_remainder` carries
    /// the fraction kept for the next elapsed conversion. Pause is imposed by the receiving
    /// managed boundary. PreserveDebt must fit the completed-frame debt allowance.
    pub fn new(
        settings: &RuntimeTimeSettings,
        fixed: &FixedTime,
        pending: Duration,
        scaled_remainder: ScaledTimeRemainder,
    ) -> Result<Self, RuntimeTimeContinuationRejection> {
        let whole_ticks = pending.as_nanos() / fixed.timestep.as_nanos();
        if fixed.catch_up_policy == FixedCatchUpPolicy::PreserveDebt
            && whole_ticks > u128::from(fixed.max_debt_steps.get())
        {
            return Err(RuntimeTimeContinuationRejection::DebtExceeded {
                whole_ticks,
                maximum: fixed.max_debt_steps.get(),
            });
        }
        Ok(Self {
            settings: RuntimeTimeSettings {
                policy_paused: false,
                ..settings.with_paused(true)
            },
            timestep: fixed.timestep,
            max_steps_per_frame: fixed.max_steps_per_frame.get(),
            max_debt_steps: fixed.max_debt_steps.get(),
            catch_up_policy: fixed.catch_up_policy,
            pending,
            unfinished: 0,
            scaled_remainder,
        })
    }

    /// Builds a portable continuation from the supplied time resources.
    ///
    /// PreserveDebt must fit the completed-frame debt allowance. During catch-up, systems can
    /// read the live fraction with [`FixedTime::scaled_remainder`] before the debt settles.
    /// Authorization to capture or restore a managed Runtime belongs to its completed paused
    /// boundary.
    pub fn from_clocks(
        settings: &RuntimeTimeSettings,
        fixed: &FixedTime,
    ) -> Result<Self, RuntimeTimeContinuationRejection> {
        if fixed.active_frame.is_some() {
            return Err(RuntimeTimeContinuationRejection::FrameActive);
        }
        let mut snapshot = Self::new(
            settings,
            fixed,
            fixed.pending - fixed.timestep * fixed.unfinished,
            fixed.scaled_remainder,
        )?;
        snapshot.unfinished = fixed.unfinished;
        Ok(snapshot)
    }

    #[must_use]
    pub const fn timestep(self) -> Duration {
        self.timestep
    }

    #[must_use]
    pub const fn max_steps_per_frame(self) -> u32 {
        self.max_steps_per_frame
    }

    #[must_use]
    pub const fn max_debt_steps(self) -> u32 {
        self.max_debt_steps
    }

    #[must_use]
    pub const fn catch_up_policy(self) -> FixedCatchUpPolicy {
        self.catch_up_policy
    }

    #[must_use]
    pub const fn time_scale(self) -> f32 {
        self.settings.time_scale
    }

    #[must_use]
    pub const fn max_delta(self) -> Duration {
        self.settings.max_delta
    }

    #[must_use]
    pub const fn pending(self) -> Duration {
        self.pending
    }

    #[must_use]
    pub const fn scaled_remainder(self) -> ScaledTimeRemainder {
        self.scaled_remainder
    }

    #[must_use]
    pub fn remainder(self) -> Duration {
        duration_remainder(self.pending, self.timestep)
    }

    #[must_use]
    pub const fn unfinished_steps(self) -> u32 {
        self.unfinished
    }
    #[must_use]
    pub fn debt(self) -> Duration {
        self.pending - self.remainder()
    }

    fn matches_policy(self, settings: &RuntimeTimeSettings, fixed: &FixedTime) -> bool {
        self.settings.time_scale.to_bits() == settings.time_scale.to_bits()
            && self.settings.max_delta == settings.max_delta
            && self.timestep == fixed.timestep
            && self.max_steps_per_frame == fixed.max_steps_per_frame.get()
            && self.max_debt_steps == fixed.max_debt_steps.get()
            && self.catch_up_policy == fixed.catch_up_policy
    }

    pub(crate) fn capture(world: &World) -> Result<Self, RuntimeTimeContinuationRejection> {
        let settings = world
            .get_resource::<RuntimeTimeSettings>()
            .ok_or(RuntimeTimeContinuationRejection::MissingTimeResources)?;
        let fixed = world
            .get_resource::<FixedTime>()
            .ok_or(RuntimeTimeContinuationRejection::MissingTimeResources)?;
        Self::from_clocks(settings, fixed)
    }

    pub(crate) fn apply(self, world: &mut World) -> Result<(), RuntimeTimeContinuationRejection> {
        let settings = world
            .get_resource::<RuntimeTimeSettings>()
            .ok_or(RuntimeTimeContinuationRejection::MissingTimeResources)?;
        let fixed = world
            .get_resource::<FixedTime>()
            .ok_or(RuntimeTimeContinuationRejection::MissingTimeResources)?;
        if fixed.active_frame.is_some() {
            return Err(RuntimeTimeContinuationRejection::FrameActive);
        }
        if !self.matches_policy(settings, fixed) {
            return Err(RuntimeTimeContinuationRejection::PolicyMismatch);
        }
        if !world.contains_resource::<RenderTime>() {
            return Err(RuntimeTimeContinuationRejection::MissingTimeResources);
        }
        let mut updated = *fixed;
        updated.pending = self.pending + self.timestep * self.unfinished;
        updated.unfinished = self.unfinished;
        updated.scaled_remainder = self.scaled_remainder;
        let mut render = *world.resource::<RenderTime>();
        render.update_from_fixed(&updated);
        *world.resource_mut::<FixedTime>() = updated;
        *world.resource_mut::<RenderTime>() = render;
        crate::pause::project(world);
        Ok(())
    }
}

impl PartialEq for RuntimeTimeContinuation {
    fn eq(&self, other: &Self) -> bool {
        self.settings.time_scale.to_bits() == other.settings.time_scale.to_bits()
            && self.settings.max_delta == other.settings.max_delta
            && self.timestep == other.timestep
            && self.max_steps_per_frame == other.max_steps_per_frame
            && self.max_debt_steps == other.max_debt_steps
            && self.catch_up_policy == other.catch_up_policy
            && self.unfinished == other.unfinished
            && self.pending == other.pending
            && self.scaled_remainder == other.scaled_remainder
    }
}

impl Eq for RuntimeTimeContinuation {}

/// Refusal before any continuation mutation or user schedule executes.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RuntimeTimeContinuationRejection {
    #[error("time continuation is unavailable in Runtime state {state:?}")]
    Unavailable { state: RuntimeState },
    #[error("time continuation requires no pending managed control")]
    ControlPending,
    #[error("time continuation requires a completed healthy paused App frame")]
    IncompletePausedFrame,
    #[error("time continuation cannot initialize an active fixed frame")]
    FrameActive,
    #[error("time continuation requires the original time resources")]
    MissingTimeResources,
    #[error("time continuation policy differs from the receiving Runtime")]
    PolicyMismatch,
    #[error("time continuation retains {whole_ticks} whole ticks, exceeding debt cap {maximum}")]
    DebtExceeded { whole_ticks: u128, maximum: u32 },
}

/// Retains whether time initialization happened before a sticky managed fault was observed.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum RuntimeTimeContinuationError {
    #[error(transparent)]
    Rejected(#[from] RuntimeTimeContinuationRejection),
    #[error("managed time continuation faulted (applied={applied})")]
    Faulted {
        applied: bool,
        rejection: Option<RuntimeTimeContinuationRejection>,
        fault: Box<RuntimeFault>,
    },
}

impl RuntimeTimeContinuationError {
    #[must_use]
    pub const fn applied(&self) -> bool {
        matches!(self, Self::Faulted { applied: true, .. })
    }

    #[must_use]
    pub fn fault(&self) -> Option<&RuntimeFault> {
        match self {
            Self::Faulted { fault, .. } => Some(fault),
            Self::Rejected(_) => None,
        }
    }
}

#[test]
fn continuation_normalizes_signed_zero_and_requires_a_completed_frame() {
    let mut settings = RuntimeTimeSettings::default();
    let mut fixed = FixedTime::default();
    settings.set_time_scale(-0.0).unwrap();
    assert_eq!(settings.time_scale().to_bits(), 0);
    let snapshot = RuntimeTimeContinuation::from_clocks(&settings, &fixed).unwrap();
    settings.set_time_scale(0.0).unwrap();
    assert!(snapshot.matches_policy(&settings, &fixed));
    fixed
        .start_frame(FixedTime::DEFAULT_TIMESTEP, true)
        .unwrap();
    assert_eq!(
        RuntimeTimeContinuation::from_clocks(&settings, &fixed),
        Err(RuntimeTimeContinuationRejection::FrameActive)
    );
}

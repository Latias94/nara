use std::{num::NonZeroU32, time::Duration};

use bevy_platform::time::Instant;
use nara_ecs::{Resource, World, bevy_ecs::component::Mutable};
use thiserror::Error;

use crate::ScaledTimeRemainder;

#[path = "time_continuation.rs"]
mod continuation;
mod fixed_clock;
mod frame;
mod resume;
pub use resume::*;

pub use fixed_clock::{FixedClockParts, FixedClockSnapshot};
pub use frame::RuntimeFrameStatus;
pub(crate) use frame::{FrameDrive, FrameTime};

pub use continuation::{
    RuntimeTimeContinuation, RuntimeTimeContinuationError, RuntimeTimeContinuationRejection,
};

/// Selects the time domain for a simulation consumer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SimClock {
    /// Unscaled frame time.
    #[default]
    Real,
    /// Scaled frame time.
    Virtual,
    /// Time advanced by simulation ticks.
    Fixed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Resource)]
pub struct RealTime {
    pub delta: Duration,
    pub elapsed: Duration,
    pub frame: u64,
}

impl RealTime {
    fn advance(self, delta: Duration) -> Result<Self, TimeFrameError> {
        Ok(Self {
            delta,
            elapsed: self.elapsed.checked_add(delta).ok_or(
                TimeFrameError::RealElapsedOverflow {
                    elapsed: self.elapsed,
                    delta,
                },
            )?,
            frame: self
                .frame
                .checked_add(1)
                .ok_or(TimeFrameError::RealFrameOverflow { frame: self.frame })?,
        })
    }

    #[must_use]
    pub const fn delta(&self) -> Duration {
        self.delta
    }

    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    pub fn delta_seconds(&self) -> f32 {
        self.delta.as_secs_f32()
    }

    #[must_use]
    pub fn delta_secs_f64(&self) -> f64 {
        self.delta.as_secs_f64()
    }

    pub fn elapsed_seconds(&self) -> f64 {
        self.elapsed.as_secs_f64()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Resource)]
pub struct VirtualTime {
    pub delta: Duration,
    pub elapsed: Duration,
    pub frame: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Resource)]
pub(crate) struct PresentationTimeRemainder(pub(crate) ScaledTimeRemainder);

impl VirtualTime {
    fn advance(self, delta: Duration) -> Result<Self, TimeFrameError> {
        Ok(Self {
            delta,
            elapsed: self.elapsed.checked_add(delta).ok_or(
                TimeFrameError::VirtualElapsedOverflow {
                    elapsed: self.elapsed,
                    delta,
                },
            )?,
            frame: self
                .frame
                .checked_add(1)
                .ok_or(TimeFrameError::VirtualFrameOverflow { frame: self.frame })?,
        })
    }

    #[must_use]
    pub const fn delta(&self) -> Duration {
        self.delta
    }

    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    pub fn delta_seconds(&self) -> f32 {
        self.delta.as_secs_f32()
    }

    pub fn elapsed_seconds(&self) -> f64 {
        self.elapsed.as_secs_f64()
    }
}

/// Start of an elapsed frame for presentation timing.
#[derive(Clone, Copy, Debug, Resource)]
pub struct FrameExecutionStart {
    frame: u64,
    started_at: Instant,
    paused: bool,
    historical: bool,
}

impl FrameExecutionStart {
    /// Whether this elapsed frame was planned without the simulation schedules.
    pub const fn is_paused(self) -> bool {
        self.paused
    }

    /// True for a reproduced display boundary, including recorded pauses.
    pub const fn is_historical(self) -> bool {
        self.historical
    }

    pub const fn frame(self) -> u64 {
        self.frame
    }

    pub const fn started_at(self) -> Instant {
        self.started_at
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Error)]
pub enum TimeSettingsError {
    #[error("time scale must be finite and non-negative, got {value}")]
    InvalidTimeScale { value: f32 },
    #[error("maximum real frame delta must be non-zero")]
    ZeroMaxDelta,
    #[error("fixed timestep must be non-zero")]
    ZeroFixedTimestep,
    #[error(
        "fixed frequency must be positive and yield a representable nonzero timestep, got {hz} Hz"
    )]
    InvalidFixedFrequency { hz: f64 },
    #[error("maximum fixed steps per frame must be non-zero")]
    ZeroMaxFixedStepsPerFrame,
    #[error("maximum fixed debt steps must be non-zero")]
    ZeroMaxFixedDebtSteps,
    #[error("fixed clock settings conflict with an active frame or retained work")]
    FixedFrameActive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FixedTimeError {
    #[error("an explicit fixed step must advance by a non-zero duration")]
    ZeroStep,
    #[error("fixed frame resume requires a checkpoint from a tick in an in-progress frame")]
    NoActiveFixedFrame,
    #[error(
        "fixed frame resume requested {steps} ticks at {step:?}, with {available} ticks at {timestep:?} available"
    )]
    InvalidFrameResume {
        steps: u32,
        step: Duration,
        available: u32,
        timestep: Duration,
    },
    #[error("real and virtual clocks do not match the completed ticks of the exact batch")]
    InvalidExactFrameClocks,
    #[error(
        "fixed catch-up would queue {pending_steps} ticks, exceeding per-frame work {max_steps_per_frame} plus debt limit {max_debt_steps}"
    )]
    CatchUpDebtExceeded {
        pending_steps: u128,
        max_steps_per_frame: u32,
        max_debt_steps: u32,
    },
    #[error("fixed pending time overflowed while adding {incoming:?} to {pending:?}")]
    PendingDurationOverflow {
        pending: Duration,
        incoming: Duration,
    },
    #[error("fixed tick {tick} cannot advance by {attempted_steps} steps")]
    TickOverflow { tick: u64, attempted_steps: u32 },
    #[error(
        "fixed elapsed time {elapsed:?} cannot advance by {attempted_steps} steps of {timestep:?}"
    )]
    ElapsedOverflow {
        elapsed: Duration,
        timestep: Duration,
        attempted_steps: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Error)]
pub enum TimeFrameError {
    #[error("required frame resource is missing: {resource}")]
    MissingResource { resource: &'static str },
    #[error("real elapsed time {elapsed:?} cannot advance by {delta:?}")]
    RealElapsedOverflow { elapsed: Duration, delta: Duration },
    #[error("real frame counter cannot advance beyond {frame}")]
    RealFrameOverflow { frame: u64 },
    #[error(
        "virtual delta cannot represent real delta {clamped_real_delta:?} scaled by {time_scale}"
    )]
    VirtualDeltaOverflow {
        clamped_real_delta: Duration,
        time_scale: f32,
    },
    #[error("virtual elapsed time {elapsed:?} cannot advance by {delta:?}")]
    VirtualElapsedOverflow { elapsed: Duration, delta: Duration },
    #[error("virtual frame counter cannot advance beyond {frame}")]
    VirtualFrameOverflow { frame: u64 },
    #[error(transparent)]
    Fixed(#[from] FixedTimeError),
}

/// Controls virtual time and simulation schedules for elapsed-time frames.
/// The runtime samples these settings before `First`. Changes made by a frame
/// system take effect on a subsequent frame.
///
/// A paused frame advances real time with zero virtual delta. It runs `First`,
/// `TaskUpdate`, `Extract`, `Prepare`, `Queue`, `Sort`, `Render`, `Cleanup`, `Last`,
/// then [`FrameCleanup`](crate::FrameCleanup). It skips `PreUpdate`, `FrameIntent`,
/// `StateTransition`, all fixed ticks (including `FixedPreStep` and `FixedUpdate`),
/// `Update` and `PostUpdate`.
///
/// Handle a resume key in [`First`](crate::CoreStage::First) after input projection
/// (`InputSet::ProjectInput` with the input plugin). Read the key directly because
/// action resolution in `PreUpdate` is skipped. To keep handling input in `Update`,
/// leave pause off and use [`set_time_scale(0.0)`](Self::set_time_scale).
///
/// Explicit [fixed steps](crate::App::step_fixed) can still run while paused.
/// [Display boundaries](crate::App::update_display_boundary) select pause independently.
#[derive(Clone, Copy, Debug, PartialEq, Resource)]
pub struct RuntimeTimeSettings {
    paused: bool,
    pub(crate) policy_paused: bool,
    time_scale: f32,
    max_delta: Duration,
}

impl Default for RuntimeTimeSettings {
    fn default() -> Self {
        Self {
            paused: false,
            policy_paused: false,
            time_scale: 1.0,
            max_delta: Duration::from_millis(250),
        }
    }
}

impl RuntimeTimeSettings {
    pub fn new(
        paused: bool,
        time_scale: f32,
        max_delta: Duration,
    ) -> Result<Self, TimeSettingsError> {
        Self::default()
            .with_paused(paused)
            .with_time_scale(time_scale)?
            .with_max_delta(max_delta)
    }

    pub const fn paused(&self) -> bool {
        self.paused || self.policy_paused
    }

    pub const fn policy_paused(&self) -> bool {
        self.policy_paused
    }

    /// Restore previously validated local controls while retaining the live host policy.
    pub(super) fn with_local_controls(self, paused: bool, time_scale: f32) -> Self {
        Self {
            paused,
            time_scale,
            ..self
        }
    }

    pub const fn explicit_paused(&self) -> bool {
        self.paused
    }

    pub const fn time_scale(&self) -> f32 {
        self.time_scale
    }

    pub const fn max_delta(&self) -> Duration {
        self.max_delta
    }

    pub const fn with_paused(mut self, paused: bool) -> Self {
        self.set_paused(paused);
        self
    }

    pub fn with_time_scale(mut self, time_scale: f32) -> Result<Self, TimeSettingsError> {
        self.set_time_scale(time_scale)?;
        Ok(self)
    }

    pub fn with_max_delta(mut self, max_delta: Duration) -> Result<Self, TimeSettingsError> {
        self.set_max_delta(max_delta)?;
        Ok(self)
    }

    /// Sets whether elapsed-time frames skip simulation stages, including `Update`.
    /// See [`RuntimeTimeSettings`] for the stages that can handle resume input.
    pub const fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// Suspends simulation stages while input projection and rendering continue.
    /// Use [`Self::set_time_scale`] with zero to keep `Update` running.
    pub const fn pause(&mut self) {
        self.set_paused(true);
    }

    /// Re-enables simulation stages at the configured time scale. Call this from
    /// a stage that runs while paused, such as [`First`](crate::CoreStage::First).
    pub const fn unpause(&mut self) {
        self.set_paused(false);
    }

    /// Toggles simulation stages. A toggle in `Update` can pause the game but
    /// cannot resume it. Handle both key presses in `First` after input projection.
    pub const fn toggle_pause(&mut self) {
        self.set_paused(!self.paused);
    }

    /// Scales the clamped real delta by a finite, nonnegative factor.
    /// At zero, unpaused elapsed-time frames have zero virtual delta and run no
    /// fixed ticks. `PreUpdate`, `Update` and `PostUpdate` still run, so gameplay
    /// that ignores virtual time can still change state. The pause flag is independent.
    pub fn set_time_scale(&mut self, time_scale: f32) -> Result<(), TimeSettingsError> {
        if !time_scale.is_finite() || time_scale < 0.0 {
            return Err(TimeSettingsError::InvalidTimeScale { value: time_scale });
        }
        self.time_scale = if time_scale == 0.0 { 0.0 } else { time_scale };
        Ok(())
    }

    pub fn set_max_delta(&mut self, max_delta: Duration) -> Result<(), TimeSettingsError> {
        if max_delta.is_zero() {
            return Err(TimeSettingsError::ZeroMaxDelta);
        }
        self.max_delta = max_delta;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Resource)]
pub struct RenderTime {
    fixed: FixedTime,
    interpolation_alpha: f32,
}

impl RenderTime {
    pub const fn fixed(&self) -> FixedTime {
        self.fixed
    }

    pub fn remainder(&self) -> Duration {
        self.fixed.remainder()
    }

    pub const fn interpolation_alpha(&self) -> f32 {
        self.interpolation_alpha
    }

    fn update_from_fixed(&mut self, fixed: &FixedTime) {
        self.fixed = *fixed;
        let alpha = fixed.remainder().as_secs_f64() / fixed.timestep.as_secs_f64();
        self.interpolation_alpha = (alpha as f32).min(f32::from_bits(1.0f32.to_bits() - 1));
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum FixedCatchUpPolicy {
    #[default]
    DiscardExcess,
    PreserveDebt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FixedFrame {
    Elapsed { admitted: u32 },
    Exact { step: Duration, count: NonZeroU32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub struct FixedTime {
    timestep: Duration,
    max_steps_per_frame: NonZeroU32,
    max_debt_steps: NonZeroU32,
    catch_up_policy: FixedCatchUpPolicy,
    pending: Duration,
    // Total pending includes the reserved ticks below. Only the remaining
    // whole ticks count against the settled debt allowance.
    unfinished: u32,
    scaled_remainder: ScaledTimeRemainder,
    delta: Duration,
    elapsed: Duration,
    tick: u64,
    steps_this_frame: u32,
    capped_this_frame: bool,
    discarded_this_frame: Duration,
    active_frame: Option<FixedFrame>,
}

impl Default for FixedTime {
    fn default() -> Self {
        Self {
            timestep: Self::DEFAULT_TIMESTEP,
            max_steps_per_frame: NonZeroU32::new(Self::DEFAULT_MAX_STEPS_PER_FRAME).unwrap(),
            max_debt_steps: NonZeroU32::new(Self::DEFAULT_MAX_DEBT_STEPS).unwrap(),
            catch_up_policy: FixedCatchUpPolicy::default(),
            pending: Duration::ZERO,
            unfinished: 0,
            scaled_remainder: ScaledTimeRemainder::ZERO,
            delta: Duration::ZERO,
            elapsed: Duration::ZERO,
            tick: 0,
            steps_this_frame: 0,
            capped_this_frame: false,
            discarded_this_frame: Duration::ZERO,
            active_frame: None,
        }
    }
}

impl FixedTime {
    /// Whether the current frame is driven by explicit headless steps.
    #[must_use]
    pub const fn is_exact_frame(&self) -> bool {
        matches!(self.active_frame, Some(FixedFrame::Exact { .. }))
    }

    pub const DEFAULT_TIMESTEP: Duration = Duration::from_nanos(16_666_667);
    pub const DEFAULT_MAX_STEPS_PER_FRAME: u32 = 5;
    pub const DEFAULT_MAX_DEBT_STEPS: u32 = 120;

    pub fn new(timestep: Duration) -> Result<Self, TimeSettingsError> {
        let mut fixed = Self::default();
        fixed.set_timestep(timestep)?;
        Ok(fixed)
    }

    /// Constructs a fixed clock from its frequency in hertz.
    pub fn from_hz(hz: f64) -> Result<Self, TimeSettingsError> {
        if !hz.is_finite() || hz <= 0.0 {
            return Err(TimeSettingsError::InvalidFixedFrequency { hz });
        }
        let timestep = Duration::try_from_secs_f64(hz.recip())
            .ok()
            .filter(|step| !step.is_zero())
            .ok_or(TimeSettingsError::InvalidFixedFrequency { hz })?;
        Self::new(timestep)
    }

    pub fn with_max_steps_per_frame(mut self, steps: u32) -> Result<Self, TimeSettingsError> {
        self.set_max_steps_per_frame(steps)?;
        Ok(self)
    }

    pub fn with_max_debt_steps(mut self, steps: u32) -> Result<Self, TimeSettingsError> {
        self.set_max_debt_steps(steps)?;
        Ok(self)
    }

    /// Keeps the original clock if the new policy conflicts with work already admitted.
    /// Use [Self::try_with_catch_up_policy] to handle a rejected change explicitly.
    pub fn with_catch_up_policy(self, policy: FixedCatchUpPolicy) -> Self {
        self.try_with_catch_up_policy(policy).unwrap_or(self)
    }

    pub fn try_with_catch_up_policy(
        mut self,
        policy: FixedCatchUpPolicy,
    ) -> Result<Self, TimeSettingsError> {
        self.set_catch_up_policy(policy)?;
        Ok(self)
    }

    pub const fn timestep(&self) -> Duration {
        self.timestep
    }

    pub const fn max_steps_per_frame(&self) -> u32 {
        self.max_steps_per_frame.get()
    }

    pub const fn max_debt_steps(&self) -> u32 {
        self.max_debt_steps.get()
    }

    pub const fn catch_up_policy(&self) -> FixedCatchUpPolicy {
        self.catch_up_policy
    }

    pub fn remainder(&self) -> Duration {
        duration_remainder(self.pending, self.timestep)
    }

    pub const fn scaled_remainder(&self) -> ScaledTimeRemainder {
        self.scaled_remainder
    }

    /// Ticks admitted in an earlier elapsed batch and still awaiting execution.
    pub const fn unfinished_steps(&self) -> u32 {
        self.unfinished
    }

    pub fn debt(&self) -> Duration {
        let whole = self.pending - self.remainder();
        if self.active_frame.is_some() {
            whole
        } else {
            whole - self.timestep * self.unfinished
        }
    }

    pub const fn delta(&self) -> Duration {
        self.delta
    }

    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    #[must_use]
    pub fn delta_seconds(&self) -> f32 {
        self.delta.as_secs_f32()
    }

    #[must_use]
    pub fn elapsed_seconds(&self) -> f64 {
        self.elapsed.as_secs_f64()
    }

    pub const fn tick(&self) -> u64 {
        self.tick
    }

    pub const fn steps_this_frame(&self) -> u32 {
        self.steps_this_frame
    }

    pub const fn capped_this_frame(&self) -> bool {
        self.capped_this_frame
    }

    pub const fn discarded_this_frame(&self) -> Duration {
        self.discarded_this_frame
    }

    pub fn set_timestep(&mut self, timestep: Duration) -> Result<(), TimeSettingsError> {
        self.reconfigure(|clock| {
            if timestep.is_zero() {
                return Err(TimeSettingsError::ZeroFixedTimestep);
            }
            clock.timestep = timestep;
            Ok(())
        })
    }

    pub fn set_max_steps_per_frame(&mut self, steps: u32) -> Result<(), TimeSettingsError> {
        self.reconfigure(|clock| {
            clock.max_steps_per_frame =
                NonZeroU32::new(steps).ok_or(TimeSettingsError::ZeroMaxFixedStepsPerFrame)?;
            Ok(())
        })
    }

    pub fn set_max_debt_steps(&mut self, steps: u32) -> Result<(), TimeSettingsError> {
        self.reconfigure(|clock| {
            clock.max_debt_steps =
                NonZeroU32::new(steps).ok_or(TimeSettingsError::ZeroMaxFixedDebtSteps)?;
            Ok(())
        })
    }

    pub fn set_catch_up_policy(
        &mut self,
        policy: FixedCatchUpPolicy,
    ) -> Result<(), TimeSettingsError> {
        self.reconfigure(|clock| {
            clock.catch_up_policy = policy;
            Ok(())
        })
    }

    fn reconfigure(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<(), TimeSettingsError>,
    ) -> Result<(), TimeSettingsError> {
        if self.active_frame.is_some() || self.unfinished > 0 {
            return Err(TimeSettingsError::FixedFrameActive);
        }
        let mut candidate = *self;
        change(&mut candidate)?;
        // The new policy must still be able to represent all retained work.
        FixedClockSnapshot::capture(&candidate).map_err(|_| TimeSettingsError::FixedFrameActive)?;
        *self = candidate;
        Ok(())
    }

    fn check_advance(&self, timestep: Duration, steps: u32) -> Result<Duration, FixedTimeError> {
        self.tick
            .checked_add(u64::from(steps))
            .ok_or(FixedTimeError::TickOverflow {
                tick: self.tick,
                attempted_steps: steps,
            })?;
        timestep
            .checked_mul(steps)
            .filter(|&delta| self.elapsed.checked_add(delta).is_some())
            .ok_or(FixedTimeError::ElapsedOverflow {
                elapsed: self.elapsed,
                timestep,
                attempted_steps: steps,
            })
    }

    fn start_frame(&mut self, delta: Duration, enabled: bool) -> Result<u32, FixedTimeError> {
        self.start_limited_frame(delta, enabled, self.max_steps_per_frame())
    }

    fn start_limited_frame(
        &mut self,
        delta: Duration,
        enabled: bool,
        limit: u32,
    ) -> Result<u32, FixedTimeError> {
        if !enabled {
            self.reset_frame(FixedFrame::Elapsed { admitted: 0 });
            return Ok(0);
        }
        self.pending =
            self.pending
                .checked_add(delta)
                .ok_or(FixedTimeError::PendingDurationOverflow {
                    pending: self.pending,
                    incoming: delta,
                })?;
        let pending_steps = self.pending.as_nanos() / self.timestep.as_nanos();
        let max_steps_per_frame = self.max_steps_per_frame();
        let max_debt_steps = self.max_debt_steps();
        if self.catch_up_policy == FixedCatchUpPolicy::PreserveDebt
            && pending_steps
                > u128::from(self.unfinished.min(max_steps_per_frame))
                    + u128::from(max_steps_per_frame)
                    + u128::from(max_debt_steps)
        {
            return Err(FixedTimeError::CatchUpDebtExceeded {
                pending_steps,
                max_steps_per_frame,
                max_debt_steps,
            });
        }
        let steps = pending_steps.min(u128::from(limit)) as u32;
        self.check_advance(self.timestep, steps)?;
        // Keep the old batch in front of this frame's admission. A gate may
        // close again before any of the newly planned work can run.
        if self.catch_up_policy == FixedCatchUpPolicy::PreserveDebt {
            let queued = pending_steps
                .saturating_sub(u128::from(max_debt_steps))
                .max(u128::from(steps))
                .max(u128::from(self.unfinished));
            self.unfinished =
                u32::try_from(queued).map_err(|_| FixedTimeError::CatchUpDebtExceeded {
                    pending_steps,
                    max_steps_per_frame,
                    max_debt_steps,
                })?;
        }
        self.reset_frame(FixedFrame::Elapsed { admitted: steps });
        Ok(steps)
    }

    fn reset_frame(&mut self, frame: FixedFrame) {
        self.active_frame = Some(frame);
        self.delta = Duration::ZERO;
        self.steps_this_frame = 0;
        self.capped_this_frame = false;
        self.discarded_this_frame = Duration::ZERO;
    }

    pub(crate) fn advance_tick(&mut self, timestep: Duration) {
        self.delta = timestep;
        self.elapsed += timestep;
        self.tick += 1;
        self.steps_this_frame += 1;
    }

    pub(crate) fn consume_tick(&mut self) {
        self.pending -= self.timestep;
        self.unfinished = self.unfinished.saturating_sub(1);
        self.advance_tick(self.timestep);
    }

    fn finish_frame(&mut self, exact_step: bool) {
        if self.steps_this_frame == 0 {
            // A gate or exit can interrupt a bounded resume after planning but before tick one.
            self.capped_this_frame = false;
        } else if !exact_step && self.steps_this_frame == self.max_steps_per_frame() {
            let remainder = self.remainder();
            self.capped_this_frame = self.pending > remainder;
            if self.capped_this_frame && self.catch_up_policy == FixedCatchUpPolicy::DiscardExcess {
                self.discarded_this_frame = self.pending - remainder;
                self.pending = remainder;
            }
        }
        self.active_frame = None;
    }
}

fn duration_remainder(duration: Duration, divisor: Duration) -> Duration {
    let nanos = duration.as_nanos() % divisor.as_nanos();
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
}

pub(crate) fn get<T: Resource>(world: &World) -> Result<&T, TimeFrameError> {
    world.get_resource().ok_or(TimeFrameError::MissingResource {
        resource: std::any::type_name::<T>(),
    })
}

pub(crate) fn get_mut<T: Resource<Mutability = Mutable>>(
    world: &mut World,
) -> Result<nara_ecs::Mut<'_, T>, TimeFrameError> {
    world
        .get_resource_mut()
        .ok_or(TimeFrameError::MissingResource {
            resource: std::any::type_name::<T>(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_frequency_requires_a_representable_positive_interval() {
        assert_eq!(
            FixedTime::from_hz(60.0).unwrap().timestep(),
            FixedTime::DEFAULT_TIMESTEP
        );
        assert_eq!(
            FixedTime::from_hz(1e9).unwrap().timestep(),
            Duration::from_nanos(1)
        );
        for frequency in [0.0, -60.0, f64::NAN, f64::INFINITY, 1e12, 1e-25] {
            assert!(matches!(
                FixedTime::from_hz(frequency),
                Err(TimeSettingsError::InvalidFixedFrequency { .. })
            ));
        }
    }

    #[test]
    fn pause_controls_and_real_delta_keep_their_clock_semantics() {
        let mut settings = RuntimeTimeSettings::default();
        settings.pause();
        assert!(settings.paused());
        settings.toggle_pause();
        assert!(!settings.paused());
        settings.toggle_pause();
        assert!(settings.paused());
        settings.unpause();
        assert!(!settings.paused());
        let real = RealTime::default()
            .advance(Duration::from_nanos(1_000_000_001))
            .unwrap();
        assert_eq!(real.delta_secs_f64(), 1.000_000_001);
    }

    #[test]
    fn fixed_seconds_report_last_tick_and_accumulated_time() {
        let mut fixed = FixedTime::default();
        assert_eq!(fixed.delta_seconds(), 0.0);
        assert_eq!(fixed.elapsed_seconds(), 0.0);

        fixed.advance_tick(Duration::from_millis(500));
        fixed.advance_tick(Duration::from_millis(125));
        assert_eq!(fixed.delta_seconds(), 0.125);
        assert_eq!(fixed.elapsed_seconds(), 0.625);
    }
}

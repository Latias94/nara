use super::*;
use crate::FixedCheckpointError;

/// Validated portable fields for constructing a [`FixedClockSnapshot`] across worlds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedClockParts {
    pub timestep: Duration,
    pub max_steps_per_frame: NonZeroU32,
    pub max_debt_steps: NonZeroU32,
    pub catch_up_policy: FixedCatchUpPolicy,
    pub pending: Duration,
    pub unfinished_steps: u32,
    pub scaled_remainder: ScaledTimeRemainder,
    pub delta: Duration,
    pub elapsed: Duration,
    pub tick: u64,
    pub steps_this_frame: u32,
    pub capped_this_frame: bool,
    pub discarded_this_frame: Duration,
}

/// The authoritative fixed clock at a completed tick boundary, including elapsed-step debt.
/// Restoring this clock alone leaves gameplay unchanged. Rollback drivers must also restore
/// registered state at the same boundary and replay through [`crate::App::step_fixed_simulation`].
/// [`crate::App::step_fixed`] includes host work such as task updates and is for forward drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedClockSnapshot(FixedTime);

impl FixedClockSnapshot {
    pub(crate) fn capture(time: &FixedTime) -> Result<Self, FixedCheckpointError> {
        if time.active_frame.is_some() {
            return Err(FixedCheckpointError::ActiveFrame);
        }
        let snapshot = Self(*time);
        snapshot.parts().validate()?;
        Ok(snapshot)
    }

    pub const fn time(&self) -> &FixedTime {
        &self.0
    }

    /// Exports the snapshot's validated clock fields for cross-world portable checkpoints.
    #[must_use]
    pub const fn parts(&self) -> FixedClockParts {
        FixedClockParts {
            timestep: self.0.timestep,
            max_steps_per_frame: self.0.max_steps_per_frame,
            max_debt_steps: self.0.max_debt_steps,
            catch_up_policy: self.0.catch_up_policy,
            pending: self.0.pending,
            unfinished_steps: self.0.unfinished,
            scaled_remainder: self.0.scaled_remainder,
            delta: self.0.delta,
            elapsed: self.0.elapsed,
            tick: self.0.tick,
            steps_this_frame: self.0.steps_this_frame,
            capped_this_frame: self.0.capped_this_frame,
            discarded_this_frame: self.0.discarded_this_frame,
        }
    }

    /// Constructs a completed-boundary clock snapshot after validating invariants.
    pub fn try_from_parts(parts: FixedClockParts) -> Result<Self, FixedCheckpointError> {
        parts.validate()?;
        Ok(Self(FixedTime {
            timestep: parts.timestep,
            max_steps_per_frame: parts.max_steps_per_frame,
            max_debt_steps: parts.max_debt_steps,
            catch_up_policy: parts.catch_up_policy,
            pending: parts.pending,
            unfinished: parts.unfinished_steps,
            scaled_remainder: parts.scaled_remainder,
            delta: parts.delta,
            elapsed: parts.elapsed,
            tick: parts.tick,
            steps_this_frame: parts.steps_this_frame,
            capped_this_frame: parts.capped_this_frame,
            discarded_this_frame: parts.discarded_this_frame,
            active_frame: None,
        }))
    }
}

impl FixedClockParts {
    fn validate(&self) -> Result<(), FixedCheckpointError> {
        if self.timestep.is_zero() {
            return Err(FixedCheckpointError::InvalidClockSnapshot(
                "fixed timestep must be non-zero",
            ));
        }
        if self.tick == 0
            && (!self.elapsed.is_zero() || !self.delta.is_zero() || self.steps_this_frame != 0)
        {
            return Err(FixedCheckpointError::InvalidClockSnapshot(
                "tick zero cannot carry elapsed time, delta, or steps_this_frame",
            ));
        }
        if (self.steps_this_frame == 0) != self.delta.is_zero()
            || (self.tick > 0 && self.elapsed.is_zero())
            || (self.capped_this_frame && self.steps_this_frame == 0)
        {
            return Err(FixedCheckpointError::InvalidClockSnapshot(
                "fixed steps, elapsed time, delta and cap must describe a completed frame",
            ));
        }
        if self.delta > self.elapsed {
            return Err(FixedCheckpointError::InvalidClockSnapshot(
                "fixed delta cannot exceed elapsed time",
            ));
        }
        if u64::from(self.steps_this_frame) > self.tick {
            return Err(FixedCheckpointError::InvalidClockSnapshot(
                "steps_this_frame cannot exceed total fixed tick count",
            ));
        }
        if !self.capped_this_frame && !self.discarded_this_frame.is_zero() {
            return Err(FixedCheckpointError::InvalidClockSnapshot(
                "uncapped fixed clock cannot report discarded frame time",
            ));
        }
        let whole = self.pending.as_nanos() / self.timestep.as_nanos();
        let unfinished = u128::from(self.unfinished_steps);
        // An interrupted admitted batch can precede one newly admitted batch.
        let batch = u128::from(self.max_steps_per_frame.get());
        if unfinished > whole
            || unfinished > 2 * batch
            || match self.catch_up_policy {
                FixedCatchUpPolicy::DiscardExcess => unfinished != 0,
                FixedCatchUpPolicy::PreserveDebt => {
                    whole - unfinished > u128::from(self.max_debt_steps.get())
                }
            }
        {
            return Err(FixedCheckpointError::InvalidClockSnapshot(
                "invalid unfinished steps or retained debt",
            ));
        }
        Ok(())
    }
}

impl FixedTime {
    pub(crate) fn begin_simulation(
        &mut self,
        step: Duration,
        count: NonZeroU32,
    ) -> Result<(), FixedTimeError> {
        if step.is_zero() {
            return Err(FixedTimeError::ZeroStep);
        }
        self.check_advance(step, count.get())?;
        self.reset_frame(FixedFrame::Exact { step, count });
        Ok(())
    }

    pub(crate) fn finish_simulation(&mut self, frame: u64) -> RuntimeFrameStatus {
        self.finish_frame(true);
        RuntimeFrameStatus {
            frame,
            fixed_steps: self.steps_this_frame(),
            fixed_tick: self.tick(),
            fixed_elapsed: self.elapsed(),
            fixed_remainder: self.remainder(),
            fixed_debt: self.debt(),
            ..RuntimeFrameStatus::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;

    #[test]
    fn fixed_clock_parts_round_trip_and_reject_invariants() {
        let mut app = App::new();
        app.step_fixed_simulation(Duration::from_millis(16))
            .unwrap();
        let captured = app.capture_fixed_clock().unwrap();
        let rebuilt = FixedClockSnapshot::try_from_parts(captured.parts()).unwrap();
        assert_eq!(rebuilt, captured);

        let mut fresh = App::new();
        fresh.import_fixed_clock(rebuilt).unwrap();
        assert_eq!(fresh.capture_fixed_clock().unwrap(), captured);

        let parts = captured.parts();
        let idle = FixedClockParts {
            steps_this_frame: 0,
            delta: Duration::ZERO,
            ..parts
        };
        for invalid in [
            FixedClockParts {
                delta: Duration::ZERO,
                ..parts
            },
            FixedClockParts {
                steps_this_frame: 0,
                ..parts
            },
            FixedClockParts {
                elapsed: Duration::ZERO,
                ..idle
            },
            FixedClockParts {
                capped_this_frame: true,
                ..idle
            },
        ] {
            assert!(FixedClockSnapshot::try_from_parts(invalid).is_err());
        }
        FixedClockSnapshot::try_from_parts(idle).unwrap();
        let policy = FixedClockParts {
            catch_up_policy: FixedCatchUpPolicy::PreserveDebt,
            max_debt_steps: NonZeroU32::MIN,
            max_steps_per_frame: NonZeroU32::MIN,
            ..idle
        };
        for invalid in [
            FixedClockParts {
                unfinished_steps: 1,
                ..policy
            },
            FixedClockParts {
                pending: policy.timestep * 2,
                ..policy
            },
            FixedClockParts {
                pending: policy.timestep * 3,
                unfinished_steps: 3,
                ..policy
            },
            FixedClockParts {
                pending: policy.timestep,
                unfinished_steps: 1,
                catch_up_policy: FixedCatchUpPolicy::DiscardExcess,
                ..policy
            },
        ] {
            assert!(FixedClockSnapshot::try_from_parts(invalid).is_err());
        }
        app.step_fixed_simulation(Duration::from_millis(7)).unwrap();
        FixedClockSnapshot::try_from_parts(app.capture_fixed_clock().unwrap().parts()).unwrap();

        let mut zero_dt = captured.parts();
        zero_dt.timestep = Duration::ZERO;
        assert!(matches!(
            FixedClockSnapshot::try_from_parts(zero_dt),
            Err(FixedCheckpointError::InvalidClockSnapshot(_))
        ));

        let mut bad_tick_zero = captured.parts();
        bad_tick_zero.tick = 0;
        assert!(matches!(
            FixedClockSnapshot::try_from_parts(bad_tick_zero),
            Err(FixedCheckpointError::InvalidClockSnapshot(_))
        ));

        let mut delta_gt_elapsed = captured.parts();
        delta_gt_elapsed.delta = delta_gt_elapsed.elapsed + Duration::from_millis(1);
        assert!(matches!(
            FixedClockSnapshot::try_from_parts(delta_gt_elapsed),
            Err(FixedCheckpointError::InvalidClockSnapshot(_))
        ));
    }
}

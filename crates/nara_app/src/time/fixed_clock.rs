use super::*;

/// The authoritative fixed clock at a completed tick boundary, including elapsed-step debt.
/// Restoring this clock alone leaves gameplay unchanged. Rollback drivers must also restore
/// registered state at the same boundary and replay through [`crate::App::step_fixed_simulation`].
/// [`crate::App::step_fixed`] includes host work such as task updates and is for forward drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedClockSnapshot(FixedTime);

impl FixedClockSnapshot {
    pub(crate) fn capture(time: &FixedTime) -> Option<Self> {
        time.active_frame.is_none().then_some(Self(*time))
    }

    pub const fn time(&self) -> &FixedTime {
        &self.0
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

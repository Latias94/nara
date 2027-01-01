use super::*;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Resource)]
pub struct RuntimeFrameStatus {
    pub frame: u64,
    pub real_delta: Duration,
    pub virtual_delta: Duration,
    pub real_delta_clamped: bool,
    pub simulation_paused: bool,
    pub fixed_steps: u32,
    pub fixed_steps_capped: bool,
    pub fixed_tick: u64,
    pub fixed_elapsed: Duration,
    pub fixed_remainder: Duration,
    pub fixed_debt: Duration,
    pub fixed_discarded: Duration,
}

#[derive(Clone, Copy)]
pub(crate) enum FrameDrive {
    Elapsed {
        paused: bool,
    },
    BoundedResume {
        delta: Duration,
        remainder: ScaledTimeRemainder,
        limit: u32,
    },
    Exact {
        step: Duration,
        count: NonZeroU32,
    },
    DisplayBoundary {
        paused: bool,
    },
    Presentation {
        paused: bool,
    },
}

pub(crate) struct FrameTime {
    pub(super) real: RealTime,
    pub(super) virtual_time: VirtualTime,
    pub(super) fixed: FixedTime,
    pub(crate) steps: u32,
    pub(crate) paused: bool,
    pub(crate) resuming: bool,
    pub(super) clamped: bool,
    pub(super) exact_step: Option<Duration>,
    pub(super) presentation: bool,
    pub(super) presentation_remainder: Option<ScaledTimeRemainder>,
}

impl FrameTime {
    pub(crate) fn plan(
        world: &World,
        real_delta: Duration,
        drive: FrameDrive,
    ) -> Result<Self, TimeFrameError> {
        Self::plan_sample(world, real_delta, drive, false)
    }
    pub(crate) fn plan_sample(
        world: &World,
        real_delta: Duration,
        drive: FrameDrive,
        sampled: bool,
    ) -> Result<Self, TimeFrameError> {
        let settings = get::<RuntimeTimeSettings>(world)?;
        let mut fixed = *get::<FixedTime>(world)?;
        let clamped = real_delta.min(settings.max_delta);
        let mut presentation_remainder = None;
        let (virtual_delta, steps, paused, exact_step) = match drive {
            // Exact steps and display boundaries have explicit host semantics. Never
            // spend a resume allowance while a newly acquired policy pause is active.
            FrameDrive::BoundedResume { .. } if settings.paused() => {
                fixed.reset_frame(FixedFrame::Elapsed { admitted: 0 });
                (Duration::ZERO, 0, true, None)
            }
            FrameDrive::BoundedResume {
                delta,
                remainder,
                limit,
            } => {
                fixed.scaled_remainder = remainder;
                let steps = fixed.start_limited_frame(delta, true, limit)?;
                fixed.capped_this_frame =
                    fixed.pending.as_nanos() / fixed.timestep.as_nanos() > u128::from(limit);
                (delta, steps, false, None)
            }
            FrameDrive::Exact { step, count } => {
                if step.is_zero() {
                    return Err(FixedTimeError::ZeroStep.into());
                }
                let duration = fixed.check_advance(step, count.get())?;
                fixed.reset_frame(FixedFrame::Exact { step, count });
                (duration, count.get(), false, Some(step))
            }
            FrameDrive::DisplayBoundary { paused } => {
                fixed.reset_frame(FixedFrame::Elapsed { admitted: 0 });
                (Duration::ZERO, 0, paused, None)
            }
            FrameDrive::Presentation { paused } => {
                let effective_paused = paused || settings.paused();
                let virtual_delta = if effective_paused || clamped.is_zero() {
                    Duration::ZERO
                } else {
                    let remainder = world
                        .get_resource::<PresentationTimeRemainder>()
                        .copied()
                        .unwrap_or_default()
                        .0;
                    let (delta, next_remainder) = remainder
                        .advance(clamped, settings.time_scale)
                        .ok_or(TimeFrameError::VirtualDeltaOverflow {
                        clamped_real_delta: clamped,
                        time_scale: settings.time_scale,
                    })?;
                    presentation_remainder = Some(next_remainder);
                    delta
                };
                (virtual_delta, 0, effective_paused, None)
            }
            FrameDrive::Elapsed { paused } if paused || settings.paused() => {
                fixed.reset_frame(FixedFrame::Elapsed { admitted: 0 });
                (Duration::ZERO, 0, true, None)
            }
            FrameDrive::Elapsed { .. } => {
                let (delta, remainder) = fixed
                    .scaled_remainder
                    .advance(clamped, settings.time_scale)
                    .ok_or(TimeFrameError::VirtualDeltaOverflow {
                        clamped_real_delta: clamped,
                        time_scale: settings.time_scale,
                    })?;
                fixed.scaled_remainder = remainder;
                (
                    delta,
                    fixed.start_frame(delta, settings.time_scale > 0.0)?,
                    false,
                    None,
                )
            }
        };
        let real_delta = if exact_step.is_some() && steps > 1 {
            virtual_delta
        } else {
            real_delta
        };
        let mut real = *get::<RealTime>(world)?;
        if !sampled {
            real = real.advance(real_delta)?;
        } else if exact_step.is_some() && real.elapsed < real.delta {
            // A clock replaced by TaskUpdate must still support unwinding the first step.
            return Err(FixedTimeError::InvalidExactFrameClocks.into());
        }
        let mut virtual_time = get::<VirtualTime>(world)?.advance(virtual_delta)?;
        // Validate the whole batch above, but only publish the first step for intent.
        // Further elapsed time is published as the driver enters each fixed tick.
        if let Some(step) = exact_step
            && steps > 1
        {
            let remaining = step * (steps - 1);
            if sampled {
                // TaskUpdate may have installed a different real clock. Recheck the
                // remaining batch against it before admitting any simulation tick.
                for elapsed in [real.elapsed, real.delta] {
                    elapsed
                        .checked_add(remaining)
                        .ok_or(TimeFrameError::RealElapsedOverflow {
                            elapsed,
                            delta: remaining,
                        })?;
                }
            } else {
                real.delta -= remaining;
                real.elapsed -= remaining;
            }
            virtual_time.delta -= remaining;
            virtual_time.elapsed -= remaining;
        }
        get::<RenderTime>(world)?;
        get::<RuntimeFrameStatus>(world)?;
        get::<crate::AppExitRequests>(world)?;
        Ok(Self {
            real,
            virtual_time,
            fixed,
            steps,
            clamped: exact_step.is_none() && clamped != real_delta,
            paused,
            exact_step,
            resuming: false,
            presentation: matches!(drive, FrameDrive::Presentation { .. }),
            presentation_remainder,
        })
    }

    pub(crate) fn sample_services(&self, world: &mut World) -> Result<(), TimeFrameError> {
        *get_mut::<RealTime>(world)? = self.real;
        Ok(())
    }
    pub(crate) const fn is_exact(&self) -> bool {
        self.exact_step.is_some()
    }

    pub(crate) fn start(
        &self,
        world: &mut World,
        started_at: Instant,
        historical: bool,
    ) -> Result<(), TimeFrameError> {
        if self.resuming {
            return Ok(());
        }
        *get_mut::<RealTime>(world)? = self.real;
        *get_mut::<VirtualTime>(world)? = self.virtual_time;
        if let Some(remainder) = self.presentation_remainder {
            if let Some(mut slot) = world.get_resource_mut::<PresentationTimeRemainder>() {
                slot.0 = remainder;
            } else {
                world.insert_resource(PresentationTimeRemainder(remainder));
            }
        }
        if !self.presentation {
            *get_mut::<FixedTime>(world)? = self.fixed;
        }
        if self.exact_step.is_none() {
            world.insert_resource(FrameExecutionStart {
                frame: self.real.frame,
                started_at,
                paused: self.paused,
                historical,
            });
        }
        Ok(())
    }

    pub(crate) fn advance_fixed(&mut self, world: &mut World) -> Result<(), TimeFrameError> {
        if let Some(step) = self.exact_step {
            if self.fixed.steps_this_frame() > 0 {
                self.real.delta += step;
                self.real.elapsed += step;
                self.virtual_time.delta += step;
                self.virtual_time.elapsed += step;
                *get_mut::<RealTime>(world)? = self.real;
                *get_mut::<VirtualTime>(world)? = self.virtual_time;
            }
            self.fixed.advance_tick(step);
        } else {
            self.fixed.consume_tick();
        }
        *get_mut::<FixedTime>(world)? = self.fixed;
        Ok(())
    }

    pub(crate) fn settle(
        &mut self,
        world: &mut World,
    ) -> Result<RuntimeFrameStatus, TimeFrameError> {
        if self.exact_step.is_some() && self.fixed.steps_this_frame() == 0 {
            self.real.elapsed = self.real.elapsed.saturating_sub(self.real.delta);
            self.virtual_time.elapsed -= self.virtual_time.delta;
            self.real.delta = Duration::ZERO;
            self.virtual_time.delta = Duration::ZERO;
            *get_mut::<RealTime>(world)? = self.real;
            *get_mut::<VirtualTime>(world)? = self.virtual_time;
        }
        if self.presentation {
            let mut render_fixed = self.fixed;
            render_fixed.reset_frame(FixedFrame::Elapsed { admitted: 0 });
            render_fixed.active_frame = None;
            get_mut::<RenderTime>(world)?.update_from_fixed(&render_fixed);
        } else {
            // A paused or exact boundary must leave any suspended elapsed batch
            // intact. Only elapsed ticks consume the reservation.
            if !self.resuming
                && self.exact_step.is_none()
                && self.fixed.catch_up_policy == FixedCatchUpPolicy::PreserveDebt
            {
                debug_assert!(
                    self.fixed.unfinished
                        >= self.steps.saturating_sub(self.fixed.steps_this_frame())
                );
            }
            self.fixed.finish_frame(self.exact_step.is_some());
            *get_mut::<FixedTime>(world)? = self.fixed;
            if self.exact_step.is_none() {
                get_mut::<RenderTime>(world)?.update_from_fixed(&self.fixed);
            }
        }
        let status = RuntimeFrameStatus {
            frame: self.real.frame,
            real_delta: self.real.delta,
            virtual_delta: self.virtual_time.delta,
            real_delta_clamped: self.clamped,
            simulation_paused: self.paused,
            fixed_steps: if self.presentation {
                0
            } else {
                self.fixed.steps_this_frame()
            },
            fixed_steps_capped: !self.presentation && self.fixed.capped_this_frame(),
            fixed_tick: self.fixed.tick(),
            fixed_elapsed: self.fixed.elapsed(),
            fixed_remainder: self.fixed.remainder(),
            fixed_debt: self.fixed.debt(),
            fixed_discarded: if self.presentation {
                Duration::ZERO
            } else {
                self.fixed.discarded_this_frame()
            },
        };
        *get_mut::<RuntimeFrameStatus>(world)? = status;
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_resume_continuation_keeps_the_admitted_step_limit() {
        let mut app = crate::App::new();
        let step = Duration::from_millis(10);
        let mut fixed = FixedTime::new(step)
            .unwrap()
            .with_catch_up_policy(FixedCatchUpPolicy::PreserveDebt);
        fixed.pending = Duration::from_millis(45);
        assert_eq!(fixed.max_steps_per_frame(), 5);
        app.world.insert_resource(fixed);
        let resume = ResumeSimulationSettings {
            policy: ResumeSimulationPolicy::BoundedCatchUp,
            max_steps: NonZeroU32::new(2).unwrap(),
            ..Default::default()
        };
        let mut report = ResumeSimulationReport {
            policy: resume.policy,
            ..Default::default()
        };
        let drive = report.admit(resume, &app.world, false).unwrap();
        let mut frame = FrameTime::plan(&app.world, Duration::ZERO, drive).unwrap();
        assert_eq!(frame.steps, 2);
        frame.start(&mut app.world, Instant::now(), false).unwrap();
        frame.advance_fixed(&mut app.world).unwrap();
        assert!(matches!(
            FrameTime::resume(&app.world, step, NonZeroU32::new(3).unwrap()),
            Err(TimeFrameError::Fixed(FixedTimeError::InvalidFrameResume {
                available: 1,
                ..
            }))
        ));
        let mut resumed = FrameTime::resume(&app.world, step, NonZeroU32::MIN).unwrap();
        resumed.advance_fixed(&mut app.world).unwrap();
        let status = resumed.settle(&mut app.world).unwrap();
        assert_eq!(
            (
                status.fixed_steps,
                status.fixed_debt,
                status.fixed_remainder
            ),
            (2, step * 2, Duration::from_millis(5))
        );
    }

    #[test]
    fn exact_frame_rejects_a_service_clock_that_cannot_unwind() {
        let mut app = crate::App::new();
        let world = app.world_mut().unwrap();
        let step = FixedTime::DEFAULT_TIMESTEP;
        let drive = FrameDrive::Exact {
            step,
            count: NonZeroU32::MIN,
        };
        let mut time = FrameTime::plan(world, step, drive).unwrap();
        time.sample_services(world).unwrap();
        world.resource_mut::<RealTime>().elapsed = Duration::ZERO;
        assert!(matches!(
            FrameTime::plan_sample(world, step, drive, true),
            Err(TimeFrameError::Fixed(
                FixedTimeError::InvalidExactFrameClocks
            ))
        ));
        time.settle(world).unwrap();
        let real = world.resource::<RealTime>();
        assert_eq!((real.elapsed, real.delta), (Duration::ZERO, Duration::ZERO));
    }
}

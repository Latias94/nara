use super::*;

pub(super) struct PendingResume {
    settings: ResumeSimulationSettings,
    rebase: bool,
}

impl RuntimeInstance {
    pub fn capture_time_continuation(
        &self,
    ) -> Result<RuntimeTimeContinuation, RuntimeTimeContinuationError> {
        self.check_time_continuation()?;
        Ok(RuntimeTimeContinuation::capture(&self.app.world)?)
    }

    pub fn restore_time_continuation(
        &mut self,
        continuation: RuntimeTimeContinuation,
    ) -> Result<(), RuntimeTimeContinuationError> {
        self.check_time_continuation()?;
        let outcome = self
            .run_scope(false, |scope| {
                scope.with_world_mut(|world| continuation.apply(world))
            })
            .map_err(|error| match error {
                RuntimeScopeError::Faulted { fault } => continuation_fault(fault),
                RuntimeScopeError::Unavailable { state } => {
                    RuntimeTimeContinuationRejection::Unavailable { state }.into()
                }
            })?;
        let applied = outcome.output.is_ok();
        if applied {
            self.last_frame = None;
        }
        if let Some(fault) = outcome.post_operation_fault {
            return Err(RuntimeTimeContinuationError::Faulted {
                applied,
                rejection: outcome.output.err(),
                fault: Box::new(fault),
            });
        }
        Ok(outcome.output?)
    }

    fn check_time_continuation(&self) -> Result<(), RuntimeTimeContinuationError> {
        let state = self.state();
        if let Some(fault) = self.fault() {
            self.fault_delivered.set(true);
            return Err(continuation_fault(fault.clone()));
        }
        if state != RuntimeState::Paused {
            return Err(RuntimeTimeContinuationRejection::Unavailable { state }.into());
        }
        self.app.check_health().map_err(|fault| {
            self.fault_delivered.set(true);
            continuation_fault(fault)
        })?;
        if self.pending.is_some() {
            return Err(RuntimeTimeContinuationRejection::ControlPending.into());
        }
        if self.last_frame != Some(RuntimeFrameKind::FullFrame) {
            return Err(RuntimeTimeContinuationRejection::IncompletePausedFrame.into());
        }
        Ok(())
    }
}

fn continuation_fault(fault: RuntimeFault) -> RuntimeTimeContinuationError {
    RuntimeTimeContinuationError::Faulted {
        applied: false,
        rejection: None,
        fault: Box::new(fault),
    }
}

impl RuntimeInstance {
    pub fn resume_simulation_report(&self) -> ResumeSimulationReport {
        self.resume
    }

    pub fn simulation_availability(&self) -> SimulationAvailability {
        use SimulationAvailability::*;
        if !self.state().is_live() || self.stop.is_some() {
            Closing
        } else if self.suspended {
            Suspended
        } else if self.resume.awaiting_authority {
            AwaitingAuthority
        } else if self
            .world()
            .get_resource::<RuntimeTimeSettings>()
            .is_some_and(RuntimeTimeSettings::paused)
        {
            UserPaused
        } else if self.pending_resume.is_some() {
            ResumePending
        } else {
            Active
        }
    }

    pub(super) fn publish_simulation(&mut self) {
        let availability = self.simulation_availability();
        if self.world().get_resource::<SimulationAvailability>() != Some(&availability) {
            self.app.world.insert_resource(availability);
        }
        if self.world().get_resource::<ResumeSimulationReport>() != Some(&self.resume) {
            self.app.world.insert_resource(self.resume);
        }
    }

    fn require_live_simulation(&self) -> Result<(), ResumeSimulationError> {
        if self.simulation_availability() == SimulationAvailability::Closing {
            Err(ResumeSimulationError::Closing)
        } else {
            Ok(())
        }
    }

    pub fn suspend_simulation(&mut self) -> Result<(), ResumeSimulationError> {
        self.require_live_simulation()?;
        self.suspended = true;
        self.pending_resume = None;
        self.resume.awaiting_authority = false;
        self.publish_simulation();
        Ok(())
    }

    pub fn resume_simulation(
        &mut self,
        suspended_duration: Duration,
    ) -> Result<(), ResumeSimulationError> {
        self.require_live_simulation()?;
        if !self.suspended {
            return Ok(());
        }
        let settings = self
            .world()
            .get_resource::<ResumeSimulationSettings>()
            .copied()
            .unwrap_or_default();
        self.resume = ResumeSimulationReport {
            resume_serial: self
                .resume
                .resume_serial
                .checked_add(1)
                .ok_or(ResumeSimulationError::SerialExhausted)?,
            policy: settings.policy,
            suspended_duration,
            discarded_duration: suspended_duration,
            awaiting_authority: settings.policy
                == ResumeSimulationPolicy::ExternalAuthoritativeTime,
            ..Default::default()
        };
        self.suspended = false;
        self.pending_resume = Some(PendingResume {
            settings,
            rebase: true,
        });
        self.publish_simulation();
        Ok(())
    }

    pub fn acknowledge_authoritative_resume(
        &mut self,
        serial: u64,
    ) -> Result<(), ResumeSimulationError> {
        self.require_live_simulation()?;
        if !self.resume.awaiting_authority || self.resume.resume_serial != serial {
            return Err(ResumeSimulationError::StaleSerial);
        }
        self.resume.awaiting_authority = false;
        self.publish_simulation();
        Ok(())
    }

    pub(super) fn drive_simulation(
        &mut self,
        delta: Duration,
        paused_interval: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        crate::pause::project(&mut self.app.world);
        let paused = paused_interval || time::get::<RuntimeTimeSettings>(self.world())?.paused();
        // TaskUpdate consumes the host sample even if the gate stays closed.
        // Only the first resumed host interval is rebased. Plan virtual time
        // against a copy until FrameTime::start commits the clocks.
        let rebase = self.suspended
            || self
                .pending_resume
                .as_mut()
                .is_some_and(|pending| std::mem::take(&mut pending.rebase));
        let delta = if rebase { Duration::ZERO } else { delta };
        let mut report = self.resume;
        let drive = if self.suspended || self.resume.awaiting_authority {
            time::FrameDrive::DisplayBoundary { paused: true }
        } else if let Some(pending) = &self.pending_resume {
            report.admit(pending.settings, &self.app.world, paused)?
        } else {
            time::FrameDrive::Elapsed { paused }
        };
        if matches!(drive, time::FrameDrive::BoundedResume { .. }) {
            return self
                .app
                .run_frame_with_start(delta, drive, true, |world, time| {
                    self.pending_resume = None;
                    if !time.paused {
                        self.resume = report;
                        world.insert_resource(report);
                        world.insert_resource(SimulationAvailability::Active);
                    } else {
                        world.insert_resource(SimulationAvailability::UserPaused);
                    }
                });
        }
        self.pending_resume = None;
        self.publish_simulation();
        self.app.run_frame(delta, drive, true)
    }
}

use std::{
    cell::Cell,
    collections::VecDeque,
    fmt::{self, Debug, Display},
    num::NonZeroU32,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use nara_ecs::{
    Command, Resource, World, bevy_ecs::schedule::InternedScheduleLabel, schedule::ScheduleLabel,
};
use thiserror::Error;

use crate::{
    App, AppFrameOutcome, AppRunError, ExecutionProfile, FixedTime, RuntimeTimeContinuation,
    RuntimeTimeContinuationError, RuntimeTimeContinuationRejection, RuntimeTimeSettings, time,
};

use crate::{
    ResumeSimulationError, ResumeSimulationPolicy, ResumeSimulationReport,
    ResumeSimulationSettings, SimulationAvailability,
};

mod close;
mod control;
mod fault;
mod resume;
mod retirement;
mod scope;

pub(crate) use close::Close;
pub use close::{
    RuntimeCandidateRetirementState, RuntimeCloseCause, RuntimeCloseContext,
    RuntimeCloseErrorDisposition, RuntimeCloseEvidence, RuntimeCloseParticipant,
    RuntimeCloseParticipantError, RuntimeCloseParticipantId, RuntimeCloseParticipantPhase,
    RuntimeClosePendingParticipant, RuntimeClosePolicy, RuntimeCloseProgress,
    RuntimeWorldAccessError,
};
pub use control::{
    RuntimeControl, RuntimeControlFailure, RuntimeControlRejection, RuntimeControlRequestResult,
    RuntimeControlStatus, RuntimeControlTicket,
};
pub(crate) use fault::handle_execution_error;
pub use fault::{
    RuntimeCommandsExt, RuntimeFault, RuntimeFaultDetail, RuntimeFaultDetailError,
    RuntimeFaultKind, RuntimeFaultReporter, RuntimeValidator,
};
use resume::PendingResume;
pub use retirement::RuntimeRetirement;
pub use scope::{RuntimeDriverScope, RuntimeScheduleError, RuntimeScopeError, RuntimeScopeOutcome};

static NEXT_RUNTIME_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Resource)]
pub struct RuntimeGeneration(u64);

impl RuntimeGeneration {
    pub const fn get(self) -> u64 {
        self.0
    }

    pub(crate) fn allocate() -> Result<Self, AppRunError> {
        NEXT_RUNTIME_GENERATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map(Self)
            .map_err(|_| AppRunError::runner("runtime generation exhausted"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeState {
    Running,
    Paused,
    Faulted,
    Stopping,
    CloseIncomplete,
    Stopped,
}

impl RuntimeState {
    fn is_live(self) -> bool {
        matches!(self, Self::Running | Self::Paused)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeFrameKind {
    FullFrame,
    ExactFixedTick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeDriveOutcome {
    state: RuntimeState,
    frame: Option<(RuntimeFrameKind, AppFrameOutcome)>,
}

impl RuntimeDriveOutcome {
    pub const fn state(self) -> RuntimeState {
        self.state
    }

    pub const fn frame(self) -> Option<AppFrameOutcome> {
        match self.frame {
            Some((_, frame)) => Some(frame),
            None => None,
        }
    }

    pub const fn frame_kind(self) -> Option<RuntimeFrameKind> {
        match self.frame {
            Some((kind, _)) => Some(kind),
            None => None,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq)]
pub enum RuntimeDriveError {
    #[error("runtime faulted")]
    Faulted { fault: RuntimeFault },
}

impl RuntimeDriveError {
    pub const fn fault(&self) -> &RuntimeFault {
        match self {
            Self::Faulted { fault } => fault,
        }
    }
}

/// Drives a started App and its close participants on the thread that owns the World.
pub struct RuntimeInstance {
    suspended: bool,
    resume: ResumeSimulationReport,
    pending_resume: Option<PendingResume>,
    app: App,
    generation: RuntimeGeneration,
    state: RuntimeState,
    pending: Option<(RuntimeControlTicket, RuntimeControl)>,
    close_ticket: Option<RuntimeControlTicket>,
    stop: Option<(RuntimeControlTicket, RuntimeControlStatus)>,
    recent: VecDeque<(RuntimeControlTicket, RuntimeControlStatus)>,
    next_ticket: u64,
    last_frame: Option<RuntimeFrameKind>,
    fault_delivered: Cell<bool>,
}

impl Debug for RuntimeInstance {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeInstance")
            .field("generation", &self.generation)
            .field("state", &self.state())
            .field("fault", &self.fault())
            .finish_non_exhaustive()
    }
}

/// Startup failed. If teardown could not complete, the caller can keep driving retirement.
#[derive(Debug, Error)]
pub enum RuntimeStartError {
    #[error(transparent)]
    Startup(#[from] AppRunError),
    #[error("runtime startup failed and retirement did not complete: {startup}")]
    Retirement {
        #[source]
        startup: AppRunError,
        retirement: Box<RuntimeRetirement>,
    },
}

impl RuntimeInstance {
    pub fn start(app: App) -> Result<Self, AppRunError> {
        Self::start_with_close_policy(app, RuntimeClosePolicy::default()).map_err(|error| {
            match error {
                RuntimeStartError::Startup(startup) => startup,
                RuntimeStartError::Retirement {
                    startup,
                    retirement,
                } => AppRunError::runner_teardown(
                    startup,
                    AppRunError::runner(retirement.to_string()),
                ),
            }
        })
    }

    pub fn start_with_close_policy(
        mut app: App,
        policy: RuntimeClosePolicy,
    ) -> Result<Self, RuntimeStartError> {
        app.close.policy = policy;
        let initial = app.start().and_then(|generation| {
            crate::pause::project(&mut app.world);
            Ok((
                generation,
                time::get::<RuntimeTimeSettings>(&app.world)?.paused(),
            ))
        });
        let (generation, paused) = match initial {
            Ok(value) => value,
            Err(error) => {
                return Err(match RuntimeRetirement::new(app, true).finish() {
                    Ok(_) => RuntimeStartError::Startup(error),
                    Err(retirement) => RuntimeStartError::Retirement {
                        startup: error,
                        retirement: Box::new(retirement),
                    },
                });
            }
        };
        let state = if paused {
            RuntimeState::Paused
        } else {
            RuntimeState::Running
        };
        if paused {
            app.world
                .insert_resource(SimulationAvailability::UserPaused);
        }
        Ok(Self {
            suspended: false,
            resume: ResumeSimulationReport::default(),
            pending_resume: None,
            app,
            generation,
            state,
            pending: None,
            close_ticket: None,
            stop: None,
            recent: VecDeque::new(),
            next_ticket: 1,
            last_frame: None,
            fault_delivered: Cell::new(false),
        })
    }

    pub const fn generation(&self) -> RuntimeGeneration {
        self.generation
    }

    pub const fn execution_profile(&self) -> ExecutionProfile {
        self.app.execution_profile()
    }

    pub fn state(&self) -> RuntimeState {
        if self.state.is_live() && self.fault().is_some() {
            RuntimeState::Faulted
        } else {
            self.state
        }
    }

    pub fn close_evidence(&self) -> &RuntimeCloseEvidence {
        &self.app.close.evidence
    }

    pub fn world(&self) -> &World {
        &self.app.world
    }

    pub fn rollback_compatibility_report(&self) -> crate::RollbackCompatibilityReport {
        self.app.rollback_compatibility_report()
    }

    pub fn rollback_admission(&self) -> crate::RollbackAdmission {
        self.app.rollback_admission()
    }

    pub fn fixed_checkpoint_count(&self) -> usize {
        self.app.fixed_checkpoint_count()
    }

    pub const fn is_checkpoint_tainted(&self) -> bool {
        self.app.is_checkpoint_tainted()
    }

    pub fn capture_fixed_timeline(
        &self,
    ) -> Result<crate::FixedTimelineSnapshot, crate::FixedCheckpointError> {
        self.app.capture_fixed_timeline()
    }

    /// Restore at a live boundary, cancelling any abandoned simulation control.
    /// Retirement takes precedence as soon as a stop request is accepted.
    pub fn restore_fixed_timeline(
        &mut self,
        snapshot: &crate::FixedTimelineSnapshot,
    ) -> Result<(), crate::FixedCheckpointError> {
        if !self.state().is_live() || self.pending_control() == Some(RuntimeControl::Stop) {
            return Err(crate::FixedCheckpointError::RuntimeUnavailable);
        }
        let _scope = self.app.reporter.scope();
        self.app.restore_fixed_timeline(snapshot)?;
        if let Some((ticket, _)) = self.pending {
            self.cancel_pending_control(ticket);
        }
        self.last_frame = None;
        crate::pause::project(&mut self.app.world);
        if self.state().is_live() {
            self.state = if self.world().resource::<RuntimeTimeSettings>().paused() {
                RuntimeState::Paused
            } else {
                RuntimeState::Running
            };
        }
        self.publish_simulation();
        Ok(())
    }

    pub fn fault(&self) -> Option<&RuntimeFault> {
        self.app.reporter.fault_ref()
    }

    pub fn fault_reporter(&self) -> RuntimeFaultReporter {
        self.app.reporter.clone()
    }

    pub fn drive(&mut self, delta: Duration) -> Result<RuntimeDriveOutcome, RuntimeDriveError> {
        self.drive_interval(delta, false)
    }

    /// Settles elapsed time under the previous pause state when resuming a native session.
    /// The outcome reports the settled frame's state. A successfully resumed instance is
    /// ready to run the next frame even when this interval was paused.
    pub fn drive_elapsed(
        &mut self,
        delta: Duration,
    ) -> Result<RuntimeDriveOutcome, RuntimeDriveError> {
        let was_paused = self.state == RuntimeState::Paused
            || self
                .app
                .world
                .get_resource::<RuntimeTimeSettings>()
                .is_some_and(RuntimeTimeSettings::paused);
        self.drive_interval(delta, was_paused)
    }

    fn drive_interval(
        &mut self,
        delta: Duration,
        paused_interval: bool,
    ) -> Result<RuntimeDriveOutcome, RuntimeDriveError> {
        self.last_frame = None;
        let result = self.drive_inner(delta, paused_interval);
        match &result {
            Ok(outcome) if outcome.frame().is_some_and(|frame| frame.exit.is_none()) => {
                self.last_frame = outcome.frame_kind()
            }
            Err(_) => self.fault_delivered.set(true),
            _ => {}
        }
        result
    }

    fn drive_inner(
        &mut self,
        delta: Duration,
        paused_interval: bool,
    ) -> Result<RuntimeDriveOutcome, RuntimeDriveError> {
        if self.state() == RuntimeState::Faulted
            && !self
                .pending
                .is_some_and(|(_, control)| control == RuntimeControl::Stop)
        {
            if let Some((ticket, _)) = self.pending.take() {
                self.set_status(
                    ticket,
                    RuntimeControlStatus::Failed(RuntimeControlFailure::RuntimeFaulted),
                );
            }
            let fault = self
                .fault()
                .expect("a faulted runtime has a first fault")
                .clone();
            return Err(RuntimeDriveError::Faulted { fault });
        }

        if let Some((ticket, control)) = self.pending.take() {
            match control {
                RuntimeControl::Stop | RuntimeControl::RetryClose => {
                    self.state = RuntimeState::Stopping;
                    self.app.close.begin();
                    self.close_ticket = Some(ticket);
                    return Ok(RuntimeDriveOutcome {
                        state: self.state,
                        frame: None,
                    });
                }
                RuntimeControl::Pause | RuntimeControl::Resume => {
                    let paused = control == RuntimeControl::Pause;
                    let result = time::get_mut::<RuntimeTimeSettings>(&mut self.app.world)
                        .map(|mut settings| settings.set_paused(paused))
                        .map_err(AppRunError::from);
                    self.finish_control(ticket, result)?;
                }
                RuntimeControl::StepHostFrame => {
                    let result = self.app.run_frame(
                        delta,
                        time::FrameDrive::DisplayBoundary { paused: false },
                        true,
                    );
                    let frame = self.finish_control(ticket, result)?;
                    return Ok(RuntimeDriveOutcome {
                        state: self.state,
                        frame: Some((RuntimeFrameKind::FullFrame, frame)),
                    });
                }
                RuntimeControl::StepFixedTick => {
                    let result = time::get::<FixedTime>(&self.app.world)
                        .map(FixedTime::timestep)
                        .map_err(AppRunError::from)
                        .and_then(|step| {
                            self.app.run_frame(
                                delta,
                                time::FrameDrive::Exact {
                                    step,
                                    count: NonZeroU32::MIN,
                                },
                                true,
                            )
                        });
                    let frame = match result {
                        Ok(frame) if frame.status.fixed_steps != 1 => {
                            // Services can request exit even when the gate never opened.
                            if frame.exit.is_some() {
                                self.set_status(
                                    ticket,
                                    RuntimeControlStatus::Failed(RuntimeControlFailure::Cancelled),
                                );
                            } else {
                                self.pending = Some((ticket, control));
                            }
                            frame
                        }
                        completed => self.finish_control(ticket, completed)?,
                    };
                    return Ok(RuntimeDriveOutcome {
                        state: self.state,
                        frame: Some((RuntimeFrameKind::ExactFixedTick, frame)),
                    });
                }
            }
        }

        match self.state {
            RuntimeState::Running | RuntimeState::Paused => {
                let result = self.drive_simulation(delta, paused_interval);
                let frame = result.map_err(|error| self.drive_error(error))?;
                let state = if frame.status.simulation_paused {
                    RuntimeState::Paused
                } else {
                    RuntimeState::Running
                };
                let resumed = state == RuntimeState::Paused
                    && self
                        .app
                        .world
                        .get_resource::<RuntimeTimeSettings>()
                        .is_some_and(|settings| !settings.paused());
                self.state = if resumed {
                    RuntimeState::Running
                } else {
                    state
                };
                self.publish_simulation();
                return Ok(RuntimeDriveOutcome {
                    state,
                    frame: Some((RuntimeFrameKind::FullFrame, frame)),
                });
            }
            RuntimeState::Stopping => {
                self.app.drive_close();
                self.state = match self.app.close.state() {
                    RuntimeCandidateRetirementState::Retiring => RuntimeState::Stopping,
                    RuntimeCandidateRetirementState::RetirementIncomplete => {
                        RuntimeState::CloseIncomplete
                    }
                    RuntimeCandidateRetirementState::Retired => RuntimeState::Stopped,
                };
                self.finish_close_control();
            }
            _ => {}
        }
        Ok(RuntimeDriveOutcome {
            state: self.state,
            frame: None,
        })
    }

    fn drive_error(&self, error: AppRunError) -> RuntimeDriveError {
        RuntimeDriveError::Faulted {
            fault: self.app.reporter.record(RuntimeFault::app(error)),
        }
    }
}

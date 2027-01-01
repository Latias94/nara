use super::*;

#[derive(Debug, Error, Clone, PartialEq)]
pub enum RuntimeScheduleError {
    #[error("custom schedule execution is unavailable in state {state:?}")]
    Unavailable { state: RuntimeState },
    #[error("custom schedule execution is unavailable while a runtime control is pending")]
    ControlPending,
    #[error("built-in schedule {schedule:?} is driven by the runtime")]
    BuiltIn { schedule: InternedScheduleLabel },
    #[error("custom schedule {schedule:?} is missing")]
    Missing { schedule: InternedScheduleLabel },
    #[error("custom schedule execution faulted")]
    Faulted { fault: RuntimeFault },
}

impl RuntimeScheduleError {
    pub const fn fault(&self) -> Option<&RuntimeFault> {
        match self {
            Self::Faulted { fault } => Some(fault),
            _ => None,
        }
    }
}

pub struct RuntimeDriverScope<'a> {
    pending: &'a mut Option<(RuntimeControlTicket, RuntimeControl)>,
    recent: &'a mut VecDeque<(RuntimeControlTicket, RuntimeControlStatus)>,
    world: &'a mut World,
    state: RuntimeState,
}

impl RuntimeDriverScope<'_> {
    /// Withdraw a pending simulation control without cancelling retirement.
    pub fn cancel_pending_control(&mut self, ticket: RuntimeControlTicket) -> bool {
        control::cancel_control(self.pending, self.recent, ticket)
    }
    pub const fn state(&self) -> RuntimeState {
        self.state
    }

    pub fn apply_command<C: Command>(&mut self, command: C) -> C::Out {
        command.apply(self.world)
    }

    pub fn with_world_mut<R>(&mut self, operation: impl FnOnce(&mut World) -> R) -> R {
        operation(self.world)
    }
}

#[derive(Debug)]
pub struct RuntimeScopeOutcome<R> {
    pub output: R,
    /// A fault observed after the operation produced `output`.
    pub post_operation_fault: Option<RuntimeFault>,
}

#[derive(Debug, Error, Clone, PartialEq)]
pub enum RuntimeScopeError {
    #[error("runtime world access is unavailable in state {state:?}")]
    Unavailable { state: RuntimeState },
    #[error("runtime faulted during world access")]
    Faulted { fault: RuntimeFault },
}

impl RuntimeScopeError {
    pub const fn fault(&self) -> Option<&RuntimeFault> {
        match self {
            Self::Faulted { fault } => Some(fault),
            _ => None,
        }
    }
}

impl RuntimeInstance {
    pub fn apply_command<C: Command>(
        &mut self,
        command: C,
    ) -> Result<RuntimeScopeOutcome<C::Out>, RuntimeScopeError> {
        self.run_scope(false, |scope| scope.apply_command(command))
    }

    /// Native adapters can reconcile pending work in a faulted or closing runtime.
    pub fn with_driver_scope<R>(
        &mut self,
        operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> R,
    ) -> Result<RuntimeScopeOutcome<R>, RuntimeScopeError> {
        self.run_scope(true, operation)
    }

    pub(super) fn run_scope<R>(
        &mut self,
        allow_retirement: bool,
        operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> R,
    ) -> Result<RuntimeScopeOutcome<R>, RuntimeScopeError> {
        let state = self.state();
        if (!allow_retirement && !state.is_live()) || state == RuntimeState::Stopped {
            return Err(RuntimeScopeError::Unavailable { state });
        }
        let prior_fault = self.fault().is_some();
        let result = (|| {
            if state.is_live() {
                self.app.check_health()?;
            }
            let _scope = self.app.reporter.scope();
            self.app.world.increment_change_tick();
            self.app.world.check_change_ticks();
            let output = operation(&mut RuntimeDriverScope {
                pending: &mut self.pending,
                recent: &mut self.recent,
                world: &mut self.app.world,
                state,
            });
            let post_operation_fault = if state.is_live() {
                self.app.check_health().err()
            } else if !prior_fault {
                self.app.reporter.fault()
            } else {
                None
            };
            Ok(RuntimeScopeOutcome {
                output,
                post_operation_fault,
            })
        })();
        match result {
            Ok(outcome) => {
                if outcome.post_operation_fault.is_some() {
                    self.fault_delivered.set(true);
                }
                Ok(outcome)
            }
            Err(fault) => {
                self.fault_delivered.set(true);
                Err(RuntimeScopeError::Faulted {
                    fault: self.app.reporter.record(fault),
                })
            }
        }
    }

    pub fn run_schedule(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Result<(), RuntimeScheduleError> {
        let state = self.state();
        if state != RuntimeState::Running {
            return Err(RuntimeScheduleError::Unavailable { state });
        }
        if self.pending.is_some() {
            return Err(RuntimeScheduleError::ControlPending);
        }
        let schedule = schedule.intern();
        if self.app.schedule_execution.get(&schedule).map_or_else(
            || self.app.is_state_schedule(schedule),
            crate::execution::ScheduleExecution::is_lifecycle,
        ) {
            return Err(RuntimeScheduleError::BuiltIn { schedule });
        }
        if self.app.get_schedule(schedule).is_none() {
            return Err(RuntimeScheduleError::Missing { schedule });
        }
        self.app.run_schedule(schedule).map_err(|fault| {
            self.fault_delivered.set(true);
            RuntimeScheduleError::Faulted { fault }
        })
    }
}

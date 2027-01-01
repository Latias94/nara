use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeControl {
    Pause,
    Resume,
    StepFixedTick,
    StepHostFrame,
    Stop,
    RetryClose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuntimeControlTicket {
    generation: RuntimeGeneration,
    sequence: u64,
}

impl RuntimeControlTicket {
    pub const fn get(self) -> u64 {
        self.sequence
    }

    pub const fn generation(self) -> RuntimeGeneration {
        self.generation
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeControlFailure {
    Cancelled,
    SupersededByStop,
    RuntimeFaulted,
    CloseFailed,
    CloseIncomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeControlStatus {
    Pending,
    Applied,
    Failed(RuntimeControlFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeControlRejection {
    Busy,
    InvalidState {
        state: RuntimeState,
        control: RuntimeControl,
    },
    TicketExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeControlRequestResult {
    Accepted(RuntimeControlTicket),
    Rejected(RuntimeControlRejection),
}

pub(super) fn cancel_control(
    pending: &mut Option<(RuntimeControlTicket, RuntimeControl)>,
    recent: &mut VecDeque<(RuntimeControlTicket, RuntimeControlStatus)>,
    ticket: RuntimeControlTicket,
) -> bool {
    if !matches!(*pending, Some((id, RuntimeControl::Pause | RuntimeControl::Resume | RuntimeControl::StepHostFrame | RuntimeControl::StepFixedTick)) if id == ticket)
    {
        return false;
    }
    let Some((_, status)) = recent.iter_mut().rev().find(|(id, _)| *id == ticket) else {
        return false;
    };
    *status = RuntimeControlStatus::Failed(RuntimeControlFailure::Cancelled);
    *pending = None;
    true
}

impl RuntimeInstance {
    pub fn request_control(&mut self, control: RuntimeControl) -> RuntimeControlRequestResult {
        use RuntimeControlRejection as Rejection;
        use RuntimeControlRequestResult::{Accepted, Rejected};
        let state = self.state();
        if control == RuntimeControl::Stop
            && let Some((ticket, _)) = self.stop
            && matches!(
                state,
                RuntimeState::Running
                    | RuntimeState::Paused
                    | RuntimeState::Faulted
                    | RuntimeState::Stopping
            )
        {
            return Accepted(ticket);
        }
        if self.pending.is_some() && control != RuntimeControl::Stop {
            return Rejected(Rejection::Busy);
        }
        let adding_explicit_pause = state == RuntimeState::Paused
            && control == RuntimeControl::Pause
            && self
                .world()
                .get_resource::<RuntimeTimeSettings>()
                .is_some_and(|settings| settings.policy_paused() && !settings.explicit_paused());
        if !adding_explicit_pause
            && !matches!(
                (state, control),
                (
                    RuntimeState::Running,
                    RuntimeControl::Pause | RuntimeControl::Stop
                ) | (
                    RuntimeState::Paused,
                    RuntimeControl::Resume
                        | RuntimeControl::StepFixedTick
                        | RuntimeControl::StepHostFrame
                        | RuntimeControl::Stop
                ) | (RuntimeState::Faulted, RuntimeControl::Stop)
                    | (RuntimeState::CloseIncomplete, RuntimeControl::RetryClose)
            )
        {
            return Rejected(Rejection::InvalidState { state, control });
        }

        let Some(next) = self.next_ticket.checked_add(1) else {
            return Rejected(Rejection::TicketExhausted);
        };
        if let Some((previous, _)) = self.pending.take() {
            self.set_status(
                previous,
                RuntimeControlStatus::Failed(RuntimeControlFailure::SupersededByStop),
            );
        }
        let ticket = RuntimeControlTicket {
            generation: self.generation,
            sequence: self.next_ticket,
        };
        self.next_ticket = next;
        self.pending = Some((ticket, control));
        if control == RuntimeControl::Stop {
            self.stop = Some((ticket, RuntimeControlStatus::Pending));
            self.pending_resume = None;
            self.resume.awaiting_authority = false;
            self.publish_simulation();
        } else {
            const RETAINED_CONTROLS: usize = 32;
            if self.recent.len() == RETAINED_CONTROLS {
                self.recent.pop_front();
            }
            self.recent
                .push_back((ticket, RuntimeControlStatus::Pending));
        }
        Accepted(ticket)
    }

    /// Withdraw a pending simulation control. Stale tickets and retirement controls are ignored.
    pub fn cancel_pending_control(&mut self, ticket: RuntimeControlTicket) -> bool {
        cancel_control(&mut self.pending, &mut self.recent, ticket)
    }
    /// The next control to be applied at the drive boundary, if any.
    pub fn pending_control(&self) -> Option<RuntimeControl> {
        self.pending.map(|(_, control)| control)
    }

    pub fn control_status(&self, ticket: RuntimeControlTicket) -> Option<RuntimeControlStatus> {
        self.stop
            .iter()
            .chain(self.recent.iter().rev())
            .find_map(|&(entry, status)| (ticket == entry).then_some(status))
    }

    pub(super) fn set_status(
        &mut self,
        ticket: RuntimeControlTicket,
        status: RuntimeControlStatus,
    ) {
        if let Some((_, value)) = self
            .stop
            .iter_mut()
            .chain(self.recent.iter_mut().rev())
            .find(|entry| entry.0 == ticket)
        {
            *value = status;
        }
    }

    pub(super) fn finish_control<T>(
        &mut self,
        ticket: RuntimeControlTicket,
        result: Result<T, AppRunError>,
    ) -> Result<T, RuntimeDriveError> {
        let status = if result.is_ok() {
            RuntimeControlStatus::Applied
        } else {
            RuntimeControlStatus::Failed(RuntimeControlFailure::RuntimeFaulted)
        };
        self.set_status(ticket, status);
        result.map_err(|error| self.drive_error(error))
    }

    pub(super) fn finish_close_control(&mut self) {
        let status = match self.state {
            RuntimeState::Stopped if self.close_evidence().has_terminal_failure() => {
                RuntimeControlStatus::Failed(RuntimeControlFailure::CloseFailed)
            }
            RuntimeState::Stopped => RuntimeControlStatus::Applied,
            RuntimeState::CloseIncomplete => {
                RuntimeControlStatus::Failed(RuntimeControlFailure::CloseIncomplete)
            }
            _ => return,
        };
        if let Some(ticket) = self.close_ticket.take() {
            self.set_status(ticket, status);
        }
    }
}

use super::*;

impl RuntimeInstance {
    pub fn begin_retirement(self) -> RuntimeRetirement {
        RuntimeRetirement::new(self.app, self.fault_delivered.into_inner())
    }

    pub fn finish(self) -> Result<RuntimeCloseEvidence, RuntimeRetirement> {
        self.begin_retirement().finish()
    }
}

/// Holds the App until native teardown completes.
#[must_use]
pub struct RuntimeRetirement {
    app: Box<App>,
    fault_delivered: bool,
}

impl RuntimeRetirement {
    pub(crate) fn new(mut app: App, fault_delivered: bool) -> Self {
        app.close.begin();
        Self {
            app: Box::new(app),
            fault_delivered,
        }
    }

    pub fn world(&self) -> &World {
        &self.app.world
    }

    pub fn retirement_state(&self) -> RuntimeCandidateRetirementState {
        self.app.close.state()
    }

    pub fn close_evidence(&self) -> &RuntimeCloseEvidence {
        &self.app.close.evidence
    }

    pub fn fault(&self) -> Option<&RuntimeFault> {
        self.app.reporter.fault_ref()
    }

    pub fn drive_retirement(&mut self) -> RuntimeCandidateRetirementState {
        self.app.close.begin();
        self.app.drive_close();
        self.retirement_state()
    }

    pub(crate) fn finish(mut self) -> Result<RuntimeCloseEvidence, Self> {
        self.app.finish_close();
        if self.retirement_state() == RuntimeCandidateRetirementState::Retired
            && !self.close_evidence().has_terminal_failure()
            && (self.fault_delivered || self.fault().is_none())
        {
            Ok(self.close_evidence().clone())
        } else {
            Err(self)
        }
    }
}

impl Debug for RuntimeRetirement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeRetirement")
            .field("state", &self.retirement_state())
            .field("evidence", self.close_evidence())
            .field("fault", &self.fault())
            .finish_non_exhaustive()
    }
}

impl Display for RuntimeRetirement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.fault_delivered
            && let Some(fault) = self.fault()
        {
            write!(formatter, "runtime fault {fault:?}, ")?;
        }
        write!(
            formatter,
            "runtime close {:?}: {:?}",
            self.retirement_state(),
            self.close_evidence().causes()
        )
    }
}

impl std::error::Error for RuntimeRetirement {}

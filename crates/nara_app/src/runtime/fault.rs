use std::{
    cell::{Cell, RefCell},
    sync::{Arc, OnceLock, Weak},
};

use nara_ecs::{
    Commands, Resource, World,
    bevy_ecs::error::{BevyError, ErrorContext, Severity, match_severity},
};
use thiserror::Error;

use crate::{AppRunError, failure_metadata};

/// A read-only check supplied by a domain that owns runtime resources.
pub type RuntimeValidator = dyn Fn(&nara_ecs::World, Option<super::RuntimeGeneration>) -> Result<(), RuntimeFault>
    + Send
    + Sync;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeFaultKind {
    AppFrame,
    RuntimeAuthority,
    System,
    RunCondition,
    Command,
    Observer,
    RequiredService,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeFaultDetailError {
    #[error("runtime fault code is invalid")]
    InvalidCode,
    #[error("runtime fault summary is invalid")]
    InvalidSummary,
    #[error("runtime fault origin is invalid")]
    InvalidOrigin,
}

/// Source-authored metadata for a runtime failure.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[error("{summary} ({origin}, {code})")]
pub struct RuntimeFaultDetail {
    code: &'static str,
    summary: &'static str,
    origin: &'static str,
}

impl RuntimeFaultDetail {
    pub const MAX_CODE_BYTES: usize = failure_metadata::MAX_CODE_BYTES;
    pub const MAX_SUMMARY_BYTES: usize = failure_metadata::MAX_SUMMARY_BYTES;
    pub const MAX_ORIGIN_BYTES: usize = 96;

    pub fn new(
        code: &'static str,
        summary: &'static str,
        origin: &'static str,
    ) -> Result<Self, RuntimeFaultDetailError> {
        if !failure_metadata::is_valid_identifier(code, Self::MAX_CODE_BYTES, false) {
            return Err(RuntimeFaultDetailError::InvalidCode);
        }
        if !failure_metadata::is_valid_summary(summary) {
            return Err(RuntimeFaultDetailError::InvalidSummary);
        }
        if !failure_metadata::is_valid_identifier(origin, Self::MAX_ORIGIN_BYTES, true) {
            return Err(RuntimeFaultDetailError::InvalidOrigin);
        }
        Ok(Self {
            code,
            summary,
            origin,
        })
    }

    pub const fn code(self) -> &'static str {
        self.code
    }

    pub const fn summary(self) -> &'static str {
        self.summary
    }

    pub const fn origin(self) -> &'static str {
        self.origin
    }

    pub fn into_bevy_error(self) -> BevyError {
        BevyError::error(self)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeFault {
    kind: RuntimeFaultKind,
    source: &'static str,
    detail: Option<RuntimeFaultDetail>,
    app_error: Option<Box<AppRunError>>,
}

impl RuntimeFault {
    pub const fn engine(kind: RuntimeFaultKind, source: &'static str) -> Self {
        Self {
            kind,
            source,
            detail: None,
            app_error: None,
        }
    }

    pub const fn engine_with_detail(
        kind: RuntimeFaultKind,
        source: &'static str,
        detail: RuntimeFaultDetail,
    ) -> Self {
        Self {
            kind,
            source,
            detail: Some(detail),
            app_error: None,
        }
    }

    pub(crate) fn app(error: AppRunError) -> Self {
        let (kind, source, detail) = error.runtime_fault_parts().unwrap_or((
            RuntimeFaultKind::AppFrame,
            "nara.app.frame",
            None,
        ));
        Self {
            kind,
            source,
            detail,
            app_error: Some(Box::new(error)),
        }
    }

    pub const fn kind(&self) -> RuntimeFaultKind {
        self.kind
    }

    pub const fn source(&self) -> &'static str {
        self.source
    }

    pub const fn detail(&self) -> Option<RuntimeFaultDetail> {
        self.detail
    }

    pub fn app_error(&self) -> Option<&AppRunError> {
        self.app_error.as_deref()
    }
}

/// Shares the first fault with systems and native runtime adapters.
#[derive(Clone, Debug, Default, Resource)]
pub struct RuntimeFaultReporter(Arc<OnceLock<RuntimeFault>>);

impl RuntimeFaultReporter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn report(&self, fault: RuntimeFault) -> bool {
        self.0.set(fault).is_ok()
    }

    pub fn fault(&self) -> Option<RuntimeFault> {
        self.fault_ref().cloned()
    }

    pub(crate) fn fault_ref(&self) -> Option<&RuntimeFault> {
        self.0.get()
    }

    pub(crate) fn record(&self, fault: RuntimeFault) -> RuntimeFault {
        self.0.get_or_init(|| fault).clone()
    }

    pub(crate) fn scope(&self) -> ExecutionFaultScope {
        ExecutionFaultScope {
            previous: EXECUTION_REPORTER.replace(Some(self.clone())),
            observer: OBSERVER_OWNER.take(),
        }
    }

    // Bevy erases a constructed observer's system and only accepts a function
    // pointer as its handler. Its final condition and handler run synchronously
    // on the triggering thread. Keep this binding separate from the enclosing
    // schedule, even when a different app owns that schedule. Nested direct
    // world.trigger calls across apps can overwrite this single slot. Use a
    // typed observer system with App::add_observer for such calls.
    pub(crate) fn guard_observer(
        self,
        observer: nara_ecs::bevy_ecs::observer::Observer,
    ) -> nara_ecs::bevy_ecs::observer::Observer {
        observer
            .run_if(move || {
                if self.fault_ref().is_some() {
                    return false;
                }
                OBSERVER_OWNER.set(Arc::downgrade(&self.0));
                true
            })
            .with_error_handler(handle_observer_error)
    }

    pub(crate) fn record_error(&self, kind: RuntimeFaultKind, error: &BevyError) -> bool {
        if error.severity() != Severity::Error {
            return false;
        }
        let source = "nara.ecs.fallible-execution";
        let fault = match error.downcast_ref::<RuntimeFaultDetail>() {
            Some(detail) => RuntimeFault::engine_with_detail(kind, source, *detail),
            None => RuntimeFault::engine(kind, source),
        };
        self.report(fault);
        true
    }
}

thread_local! {
    // Only the dedicated raw observer handler reads this weak reference. A
    // successful trigger cannot retain a world or redirect system errors.
    static OBSERVER_OWNER: RefCell<Weak<OnceLock<RuntimeFault>>> = const { RefCell::new(Weak::new()) };
    static EXECUTION_REPORTER: Cell<Option<RuntimeFaultReporter>> = const { Cell::new(None) };
}

pub(crate) struct ExecutionFaultScope {
    previous: Option<RuntimeFaultReporter>,
    observer: Weak<OnceLock<RuntimeFault>>,
}

impl Drop for ExecutionFaultScope {
    fn drop(&mut self) {
        EXECUTION_REPORTER.set(self.previous.take());
        OBSERVER_OWNER.set(std::mem::take(&mut self.observer));
    }
}

fn handle_observer_error(error: BevyError, context: ErrorContext) {
    if let Some(owner) = OBSERVER_OWNER.take().upgrade() {
        let _scope = RuntimeFaultReporter(owner).scope();
        handle_execution_error(error, context);
    } else {
        match_severity(error, context);
    }
}

pub(crate) fn handle_execution_error(error: BevyError, context: ErrorContext) {
    let kind = match context {
        ErrorContext::System { .. } => RuntimeFaultKind::System,
        ErrorContext::RunCondition { .. } => RuntimeFaultKind::RunCondition,
        ErrorContext::Command { .. } => RuntimeFaultKind::Command,
        ErrorContext::Observer { .. } => RuntimeFaultKind::Observer,
    };
    let recorded = EXECUTION_REPORTER.with(|active| {
        let reporter = active.take();
        let recorded = reporter
            .as_ref()
            .is_some_and(|reporter| reporter.record_error(kind, &error));
        active.set(reporter);
        recorded
    });
    if !recorded {
        match_severity(error, context);
    }
}

/// Queues a fallible command that belongs to a managed world. Commands queued this
/// way skip execution after the first fault, including within a single Bevy flush.
pub trait RuntimeCommandsExt {
    fn queue_runtime_command(
        &mut self,
        command: impl FnOnce(&mut World) -> Result<(), BevyError> + Send + 'static,
    );
}

impl RuntimeCommandsExt for Commands<'_, '_> {
    fn queue_runtime_command(
        &mut self,
        command: impl FnOnce(&mut World) -> Result<(), BevyError> + Send + 'static,
    ) {
        self.queue(move |world: &mut World| -> Result<(), BevyError> {
            let reporter = world.get_resource::<RuntimeFaultReporter>().cloned();
            if reporter
                .as_ref()
                .is_some_and(|reporter| reporter.fault_ref().is_some())
            {
                return Ok(());
            }
            let _scope = reporter.as_ref().map(RuntimeFaultReporter::scope);
            match command(world) {
                Err(error)
                    if reporter.is_some_and(|reporter| {
                        reporter.record_error(RuntimeFaultKind::Command, &error)
                    }) =>
                {
                    Ok(())
                }
                result => result,
            }
        });
    }
}

#[test]
fn raw_observer_error_consumes_the_thread_local_owner() {
    use nara_ecs::bevy_ecs::prelude::{Event, Observer, On};

    #[derive(Event)]
    struct Trigger;

    let mut app = crate::App::new();
    app.add_observer(Observer::new(|_: On<Trigger>| -> Result<(), BevyError> {
        Err(BevyError::error(std::io::Error::other("observer failed")))
    }))
    .unwrap();
    app.initialize_simulation().unwrap();
    app.world_mut().unwrap().trigger(Trigger);
    let reporter = app.world().resource::<RuntimeFaultReporter>();
    assert_eq!(reporter.fault().unwrap().kind(), RuntimeFaultKind::Observer);
    assert!(OBSERVER_OWNER.take().upgrade().is_none());
}

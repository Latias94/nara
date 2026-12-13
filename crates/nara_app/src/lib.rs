//! Application startup, frame schedules, and runtime ownership.

use std::{
    any::{TypeId, type_name},
    collections::{HashMap, HashSet},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

use bevy_platform::time::Instant;
use nara_ecs::{
    Component, DetectChangesMut, ResMut, Resource, World,
    bevy_ecs::{
        component::RequiredComponentsError,
        entity_disabling::DefaultQueryFilters,
        error::FallbackErrorHandler,
        message::{Message, MessageRegistry, Messages, message_update_system},
        observer::Observer,
        schedule::{InternedScheduleLabel, InternedSystemSet, ScheduleBuildSettings, Schedules},
        system::ScheduleSystem,
        world::FromWorld,
    },
    schedule::{IntoScheduleConfigs, Schedule, ScheduleLabel, SystemSet},
};
use thiserror::Error;

use states::StateCadence;
use time::FrameDrive;

#[cfg(feature = "diagnostics")]
pub mod diagnostics;
mod execution;
mod failure_metadata;
mod plugin;
pub mod profiling;
mod runtime;
mod scaled_time;
mod states;
#[cfg(feature = "tasks")]
pub mod tasks;
mod time;

pub use execution::{ExecutionProfile, ExecutionProfileError, IntoAppObserver};
pub use plugin::{
    AddPluginsError, Plugin, PluginCategory, PluginCommitError, PluginDeclaration,
    PluginDefinition, PluginDefinitionId, PluginDomainError, PluginDomainErrorError, PluginError,
    PluginGroup, PluginGroupBuilder, PluginHook, PluginId, PluginPlanEntry, PluginPlanError,
    PluginPreflightContext, PluginPreflightResource, PluginSchemaProviderId, PluginShutdownContext,
    Plugins,
};
pub use runtime::{
    RuntimeCandidateRetirementState, RuntimeCloseCause, RuntimeCloseContext,
    RuntimeCloseErrorDisposition, RuntimeCloseEvidence, RuntimeCloseParticipant,
    RuntimeCloseParticipantError, RuntimeCloseParticipantId, RuntimeCloseParticipantPhase,
    RuntimeClosePendingParticipant, RuntimeClosePolicy, RuntimeCloseProgress, RuntimeCommandsExt,
    RuntimeControl, RuntimeControlFailure, RuntimeControlRejection, RuntimeControlRequestResult,
    RuntimeControlStatus, RuntimeControlTicket, RuntimeDriveError, RuntimeDriveOutcome,
    RuntimeDriverScope, RuntimeFault, RuntimeFaultDetail, RuntimeFaultDetailError,
    RuntimeFaultKind, RuntimeFaultReporter, RuntimeFrameKind, RuntimeGeneration, RuntimeInstance,
    RuntimeRetirement, RuntimeScheduleError, RuntimeScopeError, RuntimeScopeOutcome,
    RuntimeStartError, RuntimeState, RuntimeValidator, RuntimeWorldAccessError,
};
pub use scaled_time::ScaledTimeRemainder;
pub use states::{NextState, OnEnter, OnExit, State, StateTransition, States, in_state};
pub use time::{
    FixedCatchUpPolicy, FixedTime, FixedTimeError, FrameExecutionStart, RealTime, RenderTime,
    RuntimeFrameStatus, RuntimeTimeContinuation, RuntimeTimeContinuationError,
    RuntimeTimeContinuationRejection, RuntimeTimeSettings, SimClock, TimeFrameError,
    TimeSettingsError, VirtualTime,
};

/// Common app, schedule, state, and time imports for game code.
pub mod prelude {
    pub use crate::{
        App, AppExit, AppExitRequests, CoreStage,
        CoreStage::{First, FixedUpdate, Last, PostUpdate, PreUpdate, Update},
        FixedMessage, FixedPreStep, FixedSimSet, FixedTime, FixedUpdateSet, NextState, OnEnter,
        OnExit, Plugin, RealTime, SimClock, StartupStage,
        StartupStage::Scene as Startup,
        State, StateTransition, States, VirtualTime, in_state,
    };
}

/// A fixed-tick copy of a message that is also published to a display-frame stream.
/// Register this type with [`App::add_fixed_message`] and read it from fixed systems.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixedMessage<M: Message>(pub M);

impl<M: Message> Message for FixedMessage<M> {}

/// Monotonic per-entity generation for an accepted spatial discontinuity.
///
/// Systems that retain spatial history can compare this generation with the value from the
/// previous frame and discard history when it changes. A missing component is equivalent to
/// the default generation of zero.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpatialDiscontinuity(u64);

impl SpatialDiscontinuity {
    /// Returns the current discontinuity generation.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.0
    }

    /// Advances the generation for one accepted discontinuity.
    pub fn bump(&mut self) {
        self.0 = self.0.saturating_add(1);
    }
}

/// Applies platform state and invalidates stale presentation in [`CoreStage::First`]
/// before native input is projected or routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct FrameIngress;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ScheduleLabel)]
pub struct FrameIntent;

/// Publishes per-tick inputs after the fixed clock advances and before any `FixedUpdate` system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ScheduleLabel)]
pub struct FixedPreStep;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum FrameIntentSet {
    Prepare,
    Collect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ScheduleLabel)]
pub struct FrameCleanup;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ScheduleLabel)]
struct FixedMessageCleanup;

/// Orders work in [`FrameCleanup`] around the message buffer rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum FrameCleanupSet {
    /// Finish frame work that needs the current message buffers.
    Prepare,
    /// Advance the buffers of messages registered through [`App::add_message`].
    AdvanceMessages,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, ScheduleLabel)]
pub enum StartupStage {
    Core,
    Platform,
    Runtime,
    Scene,
    Tooling,
}

impl StartupStage {
    pub const ALL: [Self; 5] = [
        Self::Core,
        Self::Platform,
        Self::Runtime,
        Self::Scene,
        Self::Tooling,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, ScheduleLabel)]
pub enum CoreStage {
    First,
    /// Poll non-render services once per frame, including exact headless frames.
    TaskUpdate,
    PreUpdate,
    FixedUpdate,
    Update,
    PostUpdate,
    Extract,
    Prepare,
    Queue,
    Sort,
    Render,
    Cleanup,
    Last,
}

impl CoreStage {
    pub const ALL: [Self; 13] = [
        Self::First,
        Self::TaskUpdate,
        Self::PreUpdate,
        Self::FixedUpdate,
        Self::Update,
        Self::PostUpdate,
        Self::Extract,
        Self::Prepare,
        Self::Queue,
        Self::Sort,
        Self::Render,
        Self::Cleanup,
        Self::Last,
    ];

    const fn runs_while_paused(self) -> bool {
        !matches!(
            self,
            Self::PreUpdate | Self::FixedUpdate | Self::Update | Self::PostUpdate
        )
    }
}

fn built_in_schedules() -> impl Iterator<Item = InternedScheduleLabel> {
    StartupStage::ALL
        .into_iter()
        .map(|stage| stage.intern())
        .chain(CoreStage::ALL.into_iter().map(|stage| stage.intern()))
        .chain([
            FrameIntent.intern(),
            FixedPreStep.intern(),
            FixedMessageCleanup.intern(),
            StateTransition.intern(),
            FrameCleanup.intern(),
        ])
}

fn is_built_in_schedule(label: InternedScheduleLabel) -> bool {
    built_in_schedules().any(|built_in| built_in == label)
}

/// Broad fixed-update phases for plugins that span multiple simulation stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, SystemSet)]
pub enum FixedUpdateSet {
    Prepare,
    Simulate,
    Finalize,
}

/// Ordered simulation stages inside [`CoreStage::FixedUpdate`]. Tick clocks, fixed input
/// publication, and fixed state transitions are ready before `Input`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, SystemSet)]
pub enum FixedSimSet {
    /// Prepare tick input for simulation systems.
    Input,
    /// Resolve routes and publish steering.
    NavPlan,
    /// Decide and submit gameplay motion and forces.
    GameplayIntent,
    /// Solve character movement and submit kinematic targets.
    CharacterMotor,
    /// Synchronize and advance physics and publish its results.
    PhysicsStep,
    /// Evaluate animation and stage root motion.
    AnimationSample,
    /// Publish and consume the sampled root motion.
    RootMotion,
    /// Propagate committed local poses and update spatial state.
    TransformCommit,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ScheduleGraphError {
    #[error("required schedule {schedule:?} is missing")]
    Missing { schedule: InternedScheduleLabel },
    #[error("schedule {schedule:?} failed to build: {message}")]
    BuildFailed {
        schedule: InternedScheduleLabel,
        message: String,
    },
}

#[derive(Debug, Error, Clone, PartialEq)]
pub enum AppRunError {
    #[error("plugin lifecycle failed: {error}")]
    Plugin {
        #[source]
        error: PluginError,
    },
    #[error("app runner failed: {message}")]
    Runner { message: String },
    #[error("app runner failed ({prior}) and teardown failed ({teardown})")]
    RunnerTeardown {
        prior: Box<AppRunError>,
        teardown: Box<AppRunError>,
    },
    #[error("time frame planning failed: {error}")]
    Time {
        #[source]
        error: TimeFrameError,
    },
    #[error("managed runtime faulted: kind={kind:?}, source={fault_source}")]
    ManagedRuntime {
        kind: RuntimeFaultKind,
        fault_source: &'static str,
        detail: Option<RuntimeFaultDetail>,
    },
}

impl AppRunError {
    pub fn runner(message: impl Into<String>) -> Self {
        Self::Runner {
            message: message.into(),
        }
    }

    pub fn runner_teardown(prior: Self, teardown: Self) -> Self {
        Self::RunnerTeardown {
            prior: Box::new(prior),
            teardown: Box::new(teardown),
        }
    }

    pub const fn managed_runtime(kind: RuntimeFaultKind, fault_source: &'static str) -> Self {
        Self::ManagedRuntime {
            kind,
            fault_source,
            detail: None,
        }
    }

    pub const fn managed_runtime_fault(fault: &RuntimeFault) -> Self {
        Self::ManagedRuntime {
            kind: fault.kind(),
            fault_source: fault.source(),
            detail: fault.detail(),
        }
    }

    pub fn runtime_fault_detail(&self) -> Option<RuntimeFaultDetail> {
        self.runtime_fault_parts().and_then(|(_, _, detail)| detail)
    }

    pub(crate) fn runtime_fault_parts(
        &self,
    ) -> Option<(RuntimeFaultKind, &'static str, Option<RuntimeFaultDetail>)> {
        match self {
            Self::ManagedRuntime {
                kind,
                fault_source,
                detail,
            } => Some((*kind, *fault_source, *detail)),
            Self::RunnerTeardown { prior, teardown } => prior
                .runtime_fault_parts()
                .or_else(|| teardown.runtime_fault_parts()),
            _ => None,
        }
    }

    pub fn plugin_error(&self) -> Option<&PluginError> {
        match self {
            Self::Plugin { error } => Some(error),
            Self::RunnerTeardown { prior, teardown } => {
                prior.plugin_error().or_else(|| teardown.plugin_error())
            }
            _ => None,
        }
    }
}

impl From<PluginError> for AppRunError {
    fn from(error: PluginError) -> Self {
        Self::Plugin { error }
    }
}

impl From<TimeFrameError> for AppRunError {
    fn from(error: TimeFrameError) -> Self {
        Self::Time { error }
    }
}

impl From<FixedTimeError> for AppRunError {
    fn from(error: FixedTimeError) -> Self {
        TimeFrameError::from(error).into()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AppExit {
    #[default]
    Success,
    Requested,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Resource)]
pub struct AppExitRequests(Option<AppExit>);

impl AppExitRequests {
    pub fn request(&mut self, exit: AppExit) {
        self.0 = Some(exit);
    }

    pub fn request_success(&mut self) {
        self.request(AppExit::Success);
    }

    pub fn request_exit(&mut self) {
        self.request(AppExit::Requested);
    }

    pub const fn requested(&self) -> Option<AppExit> {
        self.0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AppFrameOutcome {
    pub exit: Option<AppExit>,
    pub status: RuntimeFrameStatus,
}

type Runner = Box<dyn FnOnce(App) -> Result<AppExit, AppRunError>>;

/// Owns an ECS world and its startup, fixed-step, and frame schedules.
pub struct App {
    close: runtime::Close,
    plugins: Vec<plugin::InstalledPlugin>,
    schedule_execution: HashMap<InternedScheduleLabel, execution::ScheduleExecution>,
    message_types: HashSet<TypeId>,
    fixed_message_types: HashSet<TypeId>,
    state_drivers: Vec<states::StateDriver>,
    validators: Vec<(PluginId, Arc<RuntimeValidator>)>,
    observers: Vec<Observer>,
    final_deferred: HashMap<InternedScheduleLabel, bool>,
    reporter: RuntimeFaultReporter,
    generation: Option<RuntimeGeneration>,
    configuration_error: Option<PluginError>,
    in_hook: bool,
    execution_profile: ExecutionProfile,
    runner: Option<Runner>,
    previous_update: Option<Instant>,
    world: World,
}

/// Holds a schedule outside the world while the driver runs it and any prerequisite schedules.
struct RuntimeScheduleScope<'a> {
    app: &'a mut App,
    schedule: Option<Schedule>,
}

impl Drop for RuntimeScheduleScope<'_> {
    fn drop(&mut self) {
        if let Some(schedule) = self.schedule.take() {
            self.app.schedules_mut().reinsert(schedule);
        }
    }
}

#[derive(Default, Resource)]
struct IncludeDisabledSchedules(HashSet<InternedScheduleLabel>);

/// Runs a world schedule with the disabled-entity policy registered by [`App`].
/// Like [`World::run_schedule`], this panics if the schedule is missing or invalid.
pub fn run_schedule_respecting_disabled_policy(world: &mut World, label: impl ScheduleLabel) {
    world.schedule_scope(label, |world, schedule| {
        initialize_disabled_queries(world, schedule);
        schedule.run(world);
    });
}

fn initialize_disabled_queries(world: &mut World, schedule: &mut Schedule) {
    if !schedule.is_changed()
        || !world
            .get_resource::<IncludeDisabledSchedules>()
            .is_some_and(|policy| policy.0.contains(&schedule.label()))
    {
        return;
    }
    // Scope only system and condition initialization. ScheduleBuilt observers and graph
    // construction run with the world's regular filters restored.
    if world.contains_resource::<DefaultQueryFilters>() {
        world.resource_scope::<DefaultQueryFilters, _>(|world, _| {
            schedule.graph_mut().initialize(world);
        });
    } else {
        schedule.graph_mut().initialize(world);
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        let mut world = World::new();
        world.init_resource::<RealTime>();
        world.init_resource::<VirtualTime>();
        world.init_resource::<FixedTime>();
        world.init_resource::<RenderTime>();
        world.init_resource::<RuntimeTimeSettings>();
        world.init_resource::<RuntimeFrameStatus>();
        world.init_resource::<AppExitRequests>();
        let reporter = RuntimeFaultReporter::new();
        world.insert_resource(reporter.clone());
        world.insert_resource(FallbackErrorHandler(runtime::handle_execution_error));

        let mut schedules = Schedules::new();
        let mut schedule_execution = HashMap::new();
        for label in built_in_schedules() {
            let mut schedule = Schedule::new(label);
            let execution = execution::ScheduleExecution::new(reporter.clone());
            execution.protect_lifecycle();
            ExecutionProfile::Serial.configure_executor(&mut schedule, execution.clone());
            schedule_execution.insert(label, execution);
            schedules.insert(schedule);
        }
        schedules.configure_sets(
            CoreStage::FixedUpdate,
            (
                FixedUpdateSet::Prepare,
                FixedUpdateSet::Simulate,
                FixedUpdateSet::Finalize,
            )
                .chain(),
        );
        schedules.configure_sets(
            CoreStage::FixedUpdate,
            (
                FixedSimSet::Input.in_set(FixedUpdateSet::Prepare),
                (
                    FixedSimSet::NavPlan,
                    FixedSimSet::GameplayIntent,
                    FixedSimSet::CharacterMotor,
                    FixedSimSet::PhysicsStep,
                    FixedSimSet::AnimationSample,
                    FixedSimSet::RootMotion,
                )
                    .chain()
                    .in_set(FixedUpdateSet::Simulate),
                FixedSimSet::TransformCommit.in_set(FixedUpdateSet::Finalize),
            ),
        );
        schedules.configure_sets(
            FrameIntent,
            (FrameIntentSet::Prepare, FrameIntentSet::Collect).chain(),
        );
        schedules.configure_sets(
            FrameCleanup,
            (FrameCleanupSet::Prepare, FrameCleanupSet::AdvanceMessages).chain(),
        );
        world.insert_resource(schedules);
        Self {
            close: runtime::Close::default(),
            plugins: Vec::new(),
            schedule_execution,
            message_types: HashSet::new(),
            fixed_message_types: HashSet::new(),
            state_drivers: Vec::new(),
            validators: Vec::new(),
            observers: Vec::new(),
            final_deferred: HashMap::new(),
            reporter,
            generation: None,
            configuration_error: None,
            in_hook: false,
            execution_profile: ExecutionProfile::Serial,
            runner: None,
            previous_update: None,
            world,
        }
    }

    pub fn set_runner(
        &mut self,
        runner: impl FnOnce(App) -> Result<AppExit, AppRunError> + 'static,
    ) -> &mut Self {
        self.runner = Some(Box::new(runner));
        self
    }

    /// Runs the selected platform runner or one frame when no runner is installed.
    pub fn run(&mut self) -> Result<AppExit, AppRunError> {
        if self.in_hook {
            return Err(PluginError::ConfigurationInProgress.into());
        }
        if let Some(runner) = self.runner.take() {
            return runner(std::mem::take(self));
        }
        Ok(self.update()?.exit.unwrap_or_default())
    }

    pub fn update(&mut self) -> Result<AppFrameOutcome, AppRunError> {
        let now = Instant::now();
        let delta = self
            .previous_update
            .replace(now)
            .map_or(Duration::ZERO, |previous| {
                now.saturating_duration_since(previous)
            });
        self.update_with_delta(delta)
    }

    pub fn update_with_delta(&mut self, delta: Duration) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_headless(delta, FrameDrive::Elapsed { paused: false }, true)
    }

    /// Runs a display frame with zero elapsed time and preserves any fixed-step debt.
    /// `paused` selects the display schedules for this frame independently of the time settings.
    pub fn update_display_boundary(
        &mut self,
        paused: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_headless(Duration::ZERO, FrameDrive::DisplayBoundary { paused }, true)
    }

    /// Runs one fixed tick with service polling, intent, state transitions, and frame cleanup.
    /// Any elapsed-time debt is preserved.
    pub fn step_fixed(&mut self, delta: Duration) -> Result<AppFrameOutcome, AppRunError> {
        self.step_fixed_batch(delta, NonZeroU32::MIN)
    }

    /// Runs exact fixed steps as one headless frame, preserving elapsed-time debt.
    /// [`CoreStage::TaskUpdate`], frame intent, frame state transitions, and frame cleanup
    /// run once. Fixed states and messages advance per tick. An exit request stops the batch
    /// after the current tick.
    ///
    /// The batch runs [`FixedPreStep`] and [`CoreStage::FixedUpdate`] without `PreUpdate` or
    /// `Update`. Use [`Self::add_fixed_message`] and [`Self::insert_fixed_state`] for gameplay
    /// that must remain deterministic across display frame rates or rollback.
    pub fn step_fixed_batch(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_fixed_batch(delta, steps, true)
    }

    /// Runs a fixed simulation tick with already committed world state and inputs.
    /// Live service updates are reserved for [`Self::step_fixed`] and display frames.
    pub fn step_fixed_simulation(
        &mut self,
        delta: Duration,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.step_fixed_simulation_batch(delta, NonZeroU32::MIN)
    }

    /// Re-simulates an exact batch without polling tasks, publishing asynchronous service
    /// completions, or driving managed saves. Frame-scoped intent, transitions, and cleanup
    /// keep their recorded cadence. Apply any recorded service effects at their effective tick.
    pub fn step_fixed_simulation_batch(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_fixed_batch(delta, steps, false)
    }

    /// Reproduces an empty frame boundary with zero elapsed time and no live services.
    pub fn advance_simulation_frame_boundary(
        &mut self,
        paused: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.drive_headless(
            Duration::ZERO,
            FrameDrive::DisplayBoundary { paused },
            false,
        )
    }

    fn drive_fixed_batch(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
        poll_services: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        if delta.is_zero() {
            return Err(FixedTimeError::ZeroStep.into());
        }
        self.drive_headless(
            delta,
            FrameDrive::Exact {
                step: delta,
                count: steps,
            },
            poll_services,
        )
    }

    /// Checks the restored clocks for an elapsed or exact frame and returns the next fixed tick.
    /// This check leaves the app and its fault reporter untouched.
    pub fn validate_fixed_frame_resume(
        &self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<u64, AppRunError> {
        self.check_open()?;
        let time = time::FrameTime::resume(&self.world, delta, steps)?;
        Ok(time.next_fixed_tick())
    }

    /// Finishes a checkpointed elapsed or exact frame with the requested ticks and frame cleanup.
    /// Restore the clocks and simulation from a completed fixed tick before frame cleanup.
    /// Elapsed ticks consume the frame's pending time. Exact ticks advance the frame's clocks
    /// using the original batch step and preserve elapsed-time debt. Both skip frame intent,
    /// frame-scoped state transitions and variable-rate schedules. An incompatible checkpoint
    /// returns a time error before any resume schedules run.
    pub fn resume_fixed_frame(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.check_open()?;
        let mut time = time::FrameTime::resume(&self.world, delta, steps)?;
        let starting = self.generation.is_none();
        self.start()?;
        if starting {
            time = time::FrameTime::resume(&self.world, delta, steps)?;
        }
        self.run_planned_frame(time, Instant::now(), false)
            .map_err(|error| {
                AppRunError::managed_runtime_fault(&self.reporter.record(RuntimeFault::app(error)))
            })
    }

    fn drive_headless(
        &mut self,
        delta: Duration,
        drive: FrameDrive,
        poll_services: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.start()?;
        self.run_frame(delta, drive, poll_services)
            .map_err(|error| {
                AppRunError::managed_runtime_fault(&self.reporter.record(RuntimeFault::app(error)))
            })
    }

    pub const fn world(&self) -> &World {
        &self.world
    }

    pub fn world_mut(&mut self) -> Result<&mut World, PluginError> {
        self.check_open()?;
        let labels: Vec<_> = self
            .world
            .get_resource::<Schedules>()
            .into_iter()
            .flat_map(|schedules| {
                schedules
                    .iter()
                    .filter(|(_, schedule)| schedule.is_changed())
                    .map(|(_, schedule)| schedule.label())
            })
            .collect();
        for label in labels {
            self.prepare_schedule(label);
        }
        Ok(&mut self.world)
    }

    /// Adds a cross-crate component requirement during plugin setup. An existing requirement
    /// is accepted, even if entities already use it.
    pub fn register_required_components<T: Component, R: Component + Default>(
        &mut self,
        plugin: PluginId,
    ) -> Result<(), PluginError> {
        let world = self.world_mut()?;
        let already_required = world.components().component_id::<R>().is_some_and(|id| {
            world
                .get_required_components::<T>()
                .is_some_and(|required| required.iter_ids().any(|required| required == id))
        });
        if already_required {
            return Ok(());
        }
        match world.try_register_required_components::<T, R>() {
            Ok(()) | Err(RequiredComponentsError::DuplicateRegistration(..)) => Ok(()),
            Err(error) => Err(PluginError::SetupFailed {
                plugin,
                message: format!(
                    "{} requires {}: {error}",
                    type_name::<T>(),
                    type_name::<R>()
                ),
            }),
        }
    }

    pub fn insert_resource<R: Resource>(&mut self, resource: R) -> Result<&mut Self, PluginError> {
        self.world_mut()?.insert_resource(resource);
        Ok(self)
    }

    pub fn init_resource<R: Resource + FromWorld>(&mut self) -> Result<&mut Self, PluginError> {
        self.world_mut()?.init_resource::<R>();
        Ok(self)
    }

    /// Registers a message resource and advances its buffers in [`FrameCleanupSet::AdvanceMessages`].
    pub fn add_message<M: Message>(&mut self) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        let message_type = TypeId::of::<M>();
        if self.fixed_message_types.contains(&message_type) {
            return Err(PluginError::MessageCadenceConflict {
                message: type_name::<M>(),
            });
        }
        let first = self.message_types.is_empty();
        if self.message_types.insert(message_type) {
            MessageRegistry::register_message::<M>(&mut self.world);
            if first {
                self.add_systems(
                    FrameCleanup,
                    message_update_system.in_set(FrameCleanupSet::AdvanceMessages),
                )?;
            }
        }
        Ok(self)
    }

    /// Registers a message resource whose buffers advance after each fixed tick.
    /// A message written during a tick remains readable through the next tick, and each
    /// `MessageReader` delivers it once. Use one cadence per message type.
    pub fn add_fixed_message<M: Message>(&mut self) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        let message_type = TypeId::of::<M>();
        if self.message_types.contains(&message_type) {
            return Err(PluginError::MessageCadenceConflict {
                message: type_name::<M>(),
            });
        }
        if self.fixed_message_types.insert(message_type) {
            self.world.init_resource::<Messages<M>>();
            self.add_systems(
                FixedMessageCleanup,
                |messages: Option<ResMut<Messages<M>>>| {
                    if let Some(mut messages) = messages.filter(|messages| !messages.is_empty()) {
                        messages.bypass_change_detection().update();
                    }
                },
            )?;
        }
        Ok(self)
    }

    pub fn add_systems<M>(
        &mut self,
        schedule: impl ScheduleLabel,
        systems: impl IntoScheduleConfigs<ScheduleSystem, M>,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        let label = schedule.intern();
        self.schedules_mut().add_systems(label, systems);
        Ok(self)
    }

    pub fn configure_sets<M>(
        &mut self,
        schedule: impl ScheduleLabel,
        sets: impl IntoScheduleConfigs<InternedSystemSet, M>,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        let label = schedule.intern();
        self.schedules_mut().configure_sets(label, sets);
        Ok(self)
    }

    pub fn add_observer<M>(
        &mut self,
        observer: impl IntoAppObserver<M>,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        self.observers
            .push(observer.into_app_observer(self.reporter.clone()));
        Ok(self)
    }

    pub fn init_schedule(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        self.schedules_mut().entry(schedule);
        Ok(self)
    }

    /// Initializes this schedule's systems and run conditions without default entity filters.
    /// Explicit query filters still apply, and other schedules retain their default filters.
    pub fn include_disabled_entities_in_schedule(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        let label = schedule.intern();
        self.world
            .get_resource_or_init::<IncludeDisabledSchedules>()
            .0
            .insert(label);
        self.schedules_mut().entry(label);
        Ok(self)
    }

    pub fn set_schedule_build_settings(
        &mut self,
        schedule: impl ScheduleLabel,
        settings: ScheduleBuildSettings,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        self.schedules_mut()
            .entry(schedule)
            .set_build_settings(settings);
        Ok(self)
    }

    pub fn set_schedule_apply_final_deferred(
        &mut self,
        schedule: impl ScheduleLabel,
        apply: bool,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        let schedule = schedule.intern();
        self.final_deferred.insert(schedule, apply);
        self.schedules_mut()
            .entry(schedule)
            .set_apply_final_deferred(apply);
        Ok(self)
    }

    pub fn get_schedule(&self, schedule: impl ScheduleLabel) -> Option<&Schedule> {
        self.world.get_resource::<Schedules>()?.get(schedule)
    }

    pub fn get_schedule_mut(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Result<Option<&mut Schedule>, PluginError> {
        self.check_configuration()?;
        Ok(self.schedules_mut().get_mut(schedule))
    }

    fn schedules_mut(&mut self) -> &mut Schedules {
        self.world.get_resource_or_init::<Schedules>().into_inner()
    }

    fn prepare_schedule(&mut self, label: InternedScheduleLabel) {
        let lifecycle = is_built_in_schedule(label) || self.is_state_schedule(label);
        let execution = self
            .schedule_execution
            .entry(label)
            .or_insert_with(|| execution::ScheduleExecution::new(self.reporter.clone()));
        if lifecycle {
            execution.protect_lifecycle();
        }
        if let Some(mut schedules) = self.world.get_resource_mut::<Schedules>()
            && let Some(schedule) = schedules.get_mut(label)
        {
            execution.prepare(schedule);
            if lifecycle {
                self.execution_profile
                    .configure_executor(schedule, execution.clone());
                if let Some(&apply) = self.final_deferred.get(&label) {
                    schedule.set_apply_final_deferred(apply);
                }
            }
        }
    }

    /// Plans and builds a batch of plugins. Ordering considers this batch and installed plugins.
    ///
    /// Optional plugins with missing prerequisites are skipped for this installation. Group an
    /// optional plugin and its prerequisites in one call to activate them together. Adding a
    /// plugin that was required to run before an already built plugin returns a planning error.
    pub fn add_plugins<M>(
        &mut self,
        inputs: impl Plugins<M>,
    ) -> Result<&mut Self, AddPluginsError> {
        self.check_configuration()?;
        if self.in_hook {
            return Err(PluginError::ConfigurationInProgress.into());
        }
        let plugins = plugin::prepare(inputs, &self.plugins)?;
        let entries: Vec<_> = self
            .plugins
            .iter()
            .chain(&plugins)
            .map(|installed| installed.entry)
            .collect();
        for (index, installed) in plugins.into_iter().enumerate() {
            let id = installed.entry.plugin_id();
            let context = PluginPreflightContext {
                entries: &entries,
                world: &self.world,
            };
            if let Err(error) = plugin::run_hook(id, PluginHook::Preflight, || {
                installed.plugin.preflight(&context)
            }) {
                if index == 0 && !matches!(error, PluginError::HookPanicked { .. }) {
                    return Err(error.into());
                }
                let error = PluginError::CommittedPreflightRejected {
                    plugin: id,
                    source: Box::new(error),
                };
                return Err(self.fail_configuration(error).into());
            }
            let plugin = installed.plugin.clone();
            self.plugins.push(installed);
            self.in_hook = true;
            let result = plugin::run_hook(id, PluginHook::Build, || plugin.build(self));
            self.in_hook = false;
            if let Err(error) = result {
                return Err(self.fail_configuration(error).into());
            }
        }
        Ok(self)
    }

    pub fn add_plugin<P: Plugin>(&mut self, plugin: P) -> Result<&mut Self, AddPluginsError> {
        self.add_plugins(plugin)
    }

    pub fn has_plugin(&self, id: PluginId) -> bool {
        self.plugins
            .iter()
            .any(|plugin| plugin.entry.plugin_id() == id)
    }

    pub fn installed_plugins(&self) -> impl Iterator<Item = PluginDeclaration> + '_ {
        self.plugins
            .iter()
            .map(|plugin| *plugin.entry.declaration())
    }

    pub fn register_runtime_validator(
        &mut self,
        plugin: PluginId,
        validator: Arc<RuntimeValidator>,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        if self.validators.iter().any(|(owner, _)| *owner == plugin) {
            return Err(PluginError::SetupFailed {
                plugin,
                message: "a runtime validator is already registered for this plugin".to_owned(),
            });
        }
        self.validators.push((plugin, validator));
        Ok(self)
    }

    pub fn register_close_participant(
        &mut self,
        id: RuntimeCloseParticipantId,
        participant: impl RuntimeCloseParticipant,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        self.close.register(id, participant)?;
        Ok(self)
    }

    pub const fn execution_profile(&self) -> ExecutionProfile {
        self.execution_profile
    }

    /// Selects the executor for startup, frame, and registered state lifecycle schedules.
    pub fn set_execution_profile(
        &mut self,
        profile: ExecutionProfile,
    ) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        self.execution_profile = profile;
        Ok(self)
    }

    pub fn finish(self) -> Result<RuntimeCloseEvidence, RuntimeRetirement> {
        RuntimeRetirement::new(self, true).finish()
    }

    fn check_open(&self) -> Result<(), PluginError> {
        if let Some(error) = &self.configuration_error {
            return Err(error.clone());
        }
        if !self.close.is_open() {
            return Err(PluginError::LifecycleShutdown);
        }
        Ok(())
    }

    fn check_configuration(&self) -> Result<(), PluginError> {
        self.check_open()?;
        if self.generation.is_some() {
            return Err(PluginError::AppSealed);
        }
        Ok(())
    }

    fn fail_configuration(&mut self, error: PluginError) -> PluginError {
        self.configuration_error = Some(error.clone());
        self.close.begin();
        self.drive_close();
        error
    }

    fn finish_configuration(&mut self) -> Result<(), PluginError> {
        for index in 0..self.plugins.len() {
            let installed = &self.plugins[index];
            let plugin = installed.plugin.clone();
            let id = installed.entry.plugin_id();
            self.in_hook = true;
            let result = plugin::run_hook(id, PluginHook::Finish, || plugin.finish(self));
            self.in_hook = false;
            result?;
        }
        self.execution_profile.validate()?;
        self.world
            .insert_resource(FallbackErrorHandler(runtime::handle_execution_error));
        let _scope = self.reporter.scope();
        for stage in [CoreStage::FixedUpdate, CoreStage::Cleanup] {
            let schedule = self
                .get_schedule(stage)
                .ok_or(ScheduleGraphError::Missing {
                    schedule: stage.intern(),
                })?;
            if !schedule.get_build_settings().auto_insert_apply_deferred {
                return Err(PluginError::ScheduleCompatibility { schedule: stage });
            }
        }
        let labels: Vec<_> = self
            .schedules_mut()
            .iter()
            .map(|(_, schedule)| schedule.label())
            .collect();
        for label in labels {
            self.prepare_schedule(label);
            let managed = is_built_in_schedule(label) || self.is_state_schedule(label);
            let profile = self.execution_profile;
            let execution = self.schedule_execution[&label].clone();
            let apply_deferred = if label == CoreStage::FixedUpdate.intern()
                || label == CoreStage::Cleanup.intern()
            {
                Some(true)
            } else {
                self.final_deferred.get(&label).copied()
            };
            if let Ok(initialized) = self.world.try_schedule_scope(label, |world, schedule| {
                if managed {
                    profile.configure_executor(schedule, execution);
                    if let Some(apply) = apply_deferred {
                        schedule.set_apply_final_deferred(apply);
                    }
                }
                initialize_disabled_queries(world, schedule);
                let result =
                    schedule
                        .initialize(world)
                        .map_err(|error| ScheduleGraphError::BuildFailed {
                            schedule: label,
                            message: error.to_string(schedule.graph(), world),
                        });
                if !world.contains_resource::<Schedules>() {
                    world.init_resource::<Schedules>();
                    self.reporter.record(RuntimeFault::engine(
                        RuntimeFaultKind::RuntimeAuthority,
                        "nara.app.schedules-removed",
                    ));
                }
                result
            }) {
                initialized?;
            }
            if self.reporter.fault_ref().is_some() {
                break;
            }
        }
        Ok(())
    }

    fn start(&mut self) -> Result<RuntimeGeneration, AppRunError> {
        if self.in_hook {
            return Err(PluginError::ConfigurationInProgress.into());
        }
        self.check_open()?;
        if let Some(fault) = self.reporter.fault_ref() {
            return Err(AppRunError::managed_runtime_fault(fault));
        }
        if let Some(generation) = self.generation {
            self.check_health()
                .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
            return Ok(generation);
        }
        if let Err(error) = self.finish_configuration() {
            return Err(self.fail_configuration(error).into());
        }
        self.check_health()
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        let generation = RuntimeGeneration::allocate()?;
        self.generation = Some(generation);
        self.world.insert_resource(generation);
        {
            let _scope = self.reporter.scope();
            for observer in std::mem::take(&mut self.observers) {
                self.world
                    .spawn(observer.with_error_handler(runtime::handle_execution_error));
                if self.reporter.fault_ref().is_some() {
                    break;
                }
            }
            self.world.flush();
        }
        self.check_health()
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        for stage in StartupStage::ALL {
            self.run_schedule(stage)
                .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        }
        self.enter_initial_states()?;
        time::FrameTime::plan(
            &self.world,
            Duration::ZERO,
            FrameDrive::Elapsed { paused: false },
        )
        .map_err(|error| self.reporter.record(RuntimeFault::app(error.into())))
        .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        Ok(generation)
    }

    fn check_health(&self) -> Result<(), RuntimeFault> {
        if let Some(fault) = self.reporter.fault() {
            return Err(fault);
        }
        for (_, validate) in &self.validators {
            validate(&self.world, self.generation).map_err(|fault| self.reporter.record(fault))?;
        }
        match self.reporter.fault() {
            Some(fault) => Err(fault),
            None => Ok(()),
        }
    }

    fn run_schedule(&mut self, schedule: impl ScheduleLabel) -> Result<(), RuntimeFault> {
        self.with_runtime_schedule(schedule, |app, schedule| {
            execute_runtime_schedule(&mut app.world, schedule)
        })
    }

    fn with_runtime_schedule(
        &mut self,
        schedule: impl ScheduleLabel,
        run: impl FnOnce(&mut Self, &mut Schedule) -> Result<(), RuntimeFault>,
    ) -> Result<(), RuntimeFault> {
        self.check_health()?;
        let label = schedule.intern();
        if self.get_schedule(label).is_some_and(Schedule::is_changed) {
            self.prepare_schedule(label);
        }
        let lifecycle = (is_built_in_schedule(label) || self.is_state_schedule(label))
            .then(|| self.schedule_execution.get(&label))
            .flatten()
            .cloned();
        let _scope = self.reporter.scope();
        let Some(schedule) = self
            .world
            .get_resource_mut::<Schedules>()
            .and_then(|mut schedules| schedules.remove_temporarily(label))
        else {
            if is_built_in_schedule(label) {
                return Err(self.reporter.record(RuntimeFault::app(
                    PluginError::from(ScheduleGraphError::Missing { schedule: label }).into(),
                )));
            }
            return self.check_health();
        };
        let mut scope = RuntimeScheduleScope {
            app: self,
            schedule: None,
        };
        let result = (|| {
            let _permit = lifecycle
                .as_ref()
                .map(execution::ScheduleExecution::enter_lifecycle);
            let schedule = scope.schedule.insert(schedule);
            initialize_runtime_schedule(&mut scope.app.world, schedule, label)?;
            scope.app.check_health()?;
            run(scope.app, schedule)
        })();
        drop(scope);
        result.map_err(|fault| self.reporter.record(fault))?;
        self.check_health()
    }

    fn run_frame(
        &mut self,
        delta: Duration,
        drive: FrameDrive,
        poll_services: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.check_health()
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        let started_at = Instant::now();
        let time = time::FrameTime::plan(&self.world, delta, drive)?;
        self.run_planned_frame(time, started_at, poll_services)
    }

    fn run_planned_frame(
        &mut self,
        mut time: time::FrameTime,
        started_at: Instant,
        poll_services: bool,
    ) -> Result<AppFrameOutcome, AppRunError> {
        time.start(&mut self.world, started_at);
        #[cfg(feature = "profiling")]
        let _profile = profiling::frame_span(&self.world).entered();
        let status = if time.resuming {
            self.run_fixed_ticks(&mut time, false)?
        } else if time.is_exact() {
            let intent = (|| {
                if poll_services {
                    self.frame_schedule(CoreStage::TaskUpdate)?;
                }
                self.frame_schedule(FrameIntent)
            })();
            if let Err(error) = intent {
                let _ = time.settle(&mut self.world);
                return Err(error);
            }
            self.run_fixed_ticks(&mut time, true)?
        } else {
            let mut status = RuntimeFrameStatus::default();
            for stage in CoreStage::ALL {
                if !poll_services && stage == CoreStage::TaskUpdate {
                    continue;
                }
                if stage == CoreStage::FixedUpdate {
                    status = self.run_fixed_ticks(&mut time, true)?;
                } else if !time.paused || stage.runs_while_paused() {
                    self.frame_schedule(stage)?;
                    if stage == CoreStage::PreUpdate {
                        self.frame_schedule(FrameIntent)?;
                    }
                }
            }
            status
        };
        *time::get_mut::<RuntimeFrameStatus>(&mut self.world)? = status;
        self.frame_schedule(FrameCleanup)?;
        let exit = time::get_mut::<AppExitRequests>(&mut self.world)?.0.take();
        let _scope = self.reporter.scope();
        self.world.clear_trackers();
        self.check_health()
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        Ok(AppFrameOutcome { exit, status })
    }

    fn run_fixed_ticks(
        &mut self,
        time: &mut time::FrameTime,
        transition_frame: bool,
    ) -> Result<RuntimeFrameStatus, AppRunError> {
        let result = (|| {
            if transition_frame && !time.paused {
                self.frame_schedule(StateTransition)?;
                self.transition_states(StateCadence::Frame)?;
            }
            for _ in 0..time.steps {
                if time::get::<AppExitRequests>(&self.world)?
                    .requested()
                    .is_some()
                {
                    break;
                }
                self.run_fixed_tick(time)?;
            }
            Ok::<(), AppRunError>(())
        })();
        let settled = time.settle(&mut self.world);
        result?;
        Ok(settled?)
    }

    fn run_fixed_tick(&mut self, time: &mut time::FrameTime) -> Result<(), AppRunError> {
        // Hold the validated schedule before publishing the clock and across tick hooks.
        self.with_runtime_schedule(CoreStage::FixedUpdate, |app, fixed_update| {
            app.with_runtime_schedule(FixedPreStep, |app, schedule| {
                time.advance_fixed(&mut app.world)
                    .map_err(|error| RuntimeFault::app(error.into()))?;
                execute_runtime_schedule(&mut app.world, schedule)
            })?;
            app.transition_states(StateCadence::Fixed)
                .map_err(RuntimeFault::app)?;
            execute_runtime_schedule(&mut app.world, fixed_update)
        })
        .map_err(|fault| AppRunError::managed_runtime_fault(&fault))?;
        if !self.fixed_message_types.is_empty() {
            self.frame_schedule(FixedMessageCleanup)?;
        }
        Ok(())
    }

    fn frame_schedule(&mut self, stage: impl ScheduleLabel) -> Result<(), AppRunError> {
        self.run_schedule(stage)
            .map_err(|fault| AppRunError::managed_runtime_fault(&fault))
    }

    fn drive_close(&mut self) {
        let _scope = self.reporter.scope();
        self.close.drive(&mut self.world, &self.plugins);
    }

    fn finish_close(&mut self) {
        let _scope = self.reporter.scope();
        self.close.finish(&mut self.world, &self.plugins);
    }
}

fn execute_runtime_schedule(
    world: &mut World,
    schedule: &mut Schedule,
) -> Result<(), RuntimeFault> {
    #[cfg(feature = "profiling")]
    let _profile = profiling::stage_span(world, schedule.label()).entered();
    schedule.run(world);
    require_runtime_schedules(world)
}

fn initialize_runtime_schedule(
    world: &mut World,
    schedule: &mut Schedule,
    label: InternedScheduleLabel,
) -> Result<(), RuntimeFault> {
    initialize_disabled_queries(world, schedule);
    let initialized = schedule.initialize(world).map_err(|error| {
        RuntimeFault::app(
            PluginError::from(ScheduleGraphError::BuildFailed {
                schedule: label,
                message: error.to_string(schedule.graph(), world),
            })
            .into(),
        )
    });
    require_runtime_schedules(world)?;
    initialized.map(|_| ())
}

fn require_runtime_schedules(world: &mut World) -> Result<(), RuntimeFault> {
    if world.contains_resource::<Schedules>() {
        return Ok(());
    }
    world.init_resource::<Schedules>();
    Err(RuntimeFault::engine(
        RuntimeFaultKind::RuntimeAuthority,
        "nara.app.schedules-removed",
    ))
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.finish_close()));
    }
}

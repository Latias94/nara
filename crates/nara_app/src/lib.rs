//! Application startup, frame schedules, and runtime ownership.

use std::{
    any::{TypeId, type_name},
    collections::{HashMap, HashSet},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

pub use bevy_platform::time::Instant;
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

#[deny(unsafe_code)]
mod ambiguity;
pub use ambiguity::{
    ScheduleAmbiguity, ScheduleAmbiguityPolicy, ScheduleHealth, ScheduleInspectionError,
    ScheduleReport, ScheduleSystemInfo,
};
#[deny(unsafe_code)]
mod clocks;
#[deny(unsafe_code)]
mod configuration;
#[deny(unsafe_code)]
mod pause;
pub use pause::*;

#[cfg(feature = "telemetry")]
pub use profiling::RuntimeTelemetry;

#[deny(unsafe_code)]
mod confirmed_effects;
pub use confirmed_effects::*;
#[cfg(feature = "diagnostics")]
#[deny(unsafe_code)]
pub mod diagnostics;
#[cfg(feature = "diagnostics")]
pub use diagnostics::{DiagnosticCorrelation, DiagnosticCorrelator};
#[cfg(feature = "diagnostics")]
pub use nara_core::diagnostics::*;
#[deny(unsafe_code)]
mod drive;
#[deny(unsafe_code)]
mod lifecycle_bridge;
pub use lifecycle_bridge::*;
mod execution;
#[deny(unsafe_code)]
mod failure_metadata;
#[deny(unsafe_code)]
mod fixed_checkpoint;
#[deny(unsafe_code)]
mod fixed_hooks;
pub use fixed_hooks::{
    AssetDigestKey, CheckpointRegistrationError, DescriptorKind, FixedBytes,
    FixedCapturedComponents, FixedCapturedResource, FixedCheckpoint, FixedComponentRestore,
    FixedDigestError, FixedResourceCheckpoint, FixedResourceRestore, FixedRestore,
    FixedRestorePhase, FixedRestorePreflight, capture_fixed_components_with_related,
};
#[deny(unsafe_code)]
mod plugin;
#[deny(unsafe_code)]
pub mod presentation_cue;
pub use presentation_cue::*;
#[deny(unsafe_code)]
pub mod profiling;
#[deny(unsafe_code)]
mod runtime;
#[deny(unsafe_code)]
mod scaled_time;
#[deny(unsafe_code)]
mod states;
#[cfg(feature = "tasks")]
#[deny(unsafe_code)]
pub mod tasks;
#[cfg(all(feature = "parallel-executor", not(feature = "tasks")))]
#[deny(unsafe_code)]
mod tasks;
#[deny(unsafe_code)]
mod time;

pub use clocks::{
    ClockGroupId, HitstopTimer, SimulationClock, SimulationClocks, advance_simulation_clocks,
};
pub use execution::{ExecutionProfile, ExecutionProfileError, IntoAppObserver};
pub use fixed_checkpoint::{
    FixedCheckpointError, FixedCheckpointRequirement, FixedEventLog, FixedRestoreGeneration,
    FixedSimulation, FixedStateSnapshot, FixedTimelineSnapshot, RollbackAdmission,
};
pub use plugin::{
    AddPluginsError, PlannedPluginEntry, Plugin, PluginCategory, PluginCommitError,
    PluginDeclaration, PluginDefinition, PluginDefinitionId, PluginDomainError,
    PluginDomainErrorError, PluginError, PluginGroup, PluginGroupBuilder, PluginHook, PluginId,
    PluginPlan, PluginPlanEntry, PluginPlanError, PluginPlanReport, PluginPreflightContext,
    PluginPreflightResource, PluginSchemaProviderId, PluginShutdownContext, Plugins,
    Plugins as PluginSource, RollbackCompatibility, RollbackCompatibilityReport,
    SkippedOptionalPlugin,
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
pub use states::{
    ComputedStates, DespawnOnEnter, DespawnOnExit, NextState, OnEnter, OnExit, State, StateSet,
    StateTransition, States, SubStates, in_state,
};
pub use time::{
    FixedCatchUpPolicy, FixedClockParts, FixedClockSnapshot, FixedTime, FixedTimeError,
    FrameExecutionStart, RealTime, RenderTime, ResumeSimulationError, ResumeSimulationPolicy,
    ResumeSimulationReport, ResumeSimulationSettings, RuntimeFrameStatus, RuntimeTimeContinuation,
    RuntimeTimeContinuationError, RuntimeTimeContinuationRejection, RuntimeTimeSettings, SimClock,
    SimulationAvailability, TimeFrameError, TimeSettingsError, VirtualTime,
};

/// Common app, schedule, state, and time imports for game code.
pub mod prelude {
    pub use crate::clocks::{
        ClockGroupId, HitstopTimer, SimulationClock, SimulationClocks, advance_simulation_clocks,
    };
    #[cfg(feature = "tasks")]
    pub use crate::tasks::{
        CancellationToken, CompletedTask, ScopedTaskQueue, TaskFailure, TaskId, TaskPoolKind,
    };
    pub use crate::{
        App, AppExit, AppExitRequests, ComputedStates, CoreStage,
        CoreStage::{First, FixedUpdate, Last, PostUpdate, PreUpdate, Update},
        DespawnOnEnter, DespawnOnExit, FixedMessage, FixedPreStep, FixedSimSet, FixedTime,
        FixedUpdateSet, NextState, OnEnter, OnExit, Plugin, RealTime, RollbackCompatibility,
        RollbackCompatibilityReport, ScheduleAmbiguity, ScheduleAmbiguityPolicy, SimClock,
        StartupStage,
        StartupStage::Scene as Startup,
        State, StateSet, StateTransition, States, SubStates, VirtualTime, in_state,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
enum FixedMessageCommit {
    Capture,
    Rotate,
}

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

impl From<AddPluginsError> for AppRunError {
    fn from(error: AddPluginsError) -> Self {
        match error {
            AddPluginsError::Plan(error) => Self::runner(error.to_string()),
            AddPluginsError::Plugin(error) => error.error().clone().into(),
        }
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
    fixed_checkpoints:
        std::collections::BTreeMap<&'static str, fixed_hooks::FixedCheckpointDescriptor>,
    covered_checkpointable_plugins: HashSet<PluginId>,
    checkpoint_tainted: bool,
    fixed_gates: Vec<fn(&World) -> bool>,
    fixed_commits: Vec<fn(&mut World)>,
    rollback_messages: Vec<fixed_checkpoint::RollbackMessage>,
    clear_fixed_messages: Vec<fn(&mut World)>,
    state_drivers: Vec<states::StateDriver>,
    validators: Vec<(PluginId, Arc<RuntimeValidator>)>,
    observers: Vec<Observer>,
    final_deferred: HashMap<InternedScheduleLabel, bool>,
    ambiguity: ambiguity::AmbiguitySettings,
    reporter: RuntimeFaultReporter,
    app_id: nara_ecs::bevy_ecs::world::WorldId,
    config_generation: u64,
    // Only changes to the set of captured or cleared slots invalidate snapshots.
    // Configuration edits also include ordinary world borrows and startup.
    fixed_registration_generation: u64,
    generation: Option<RuntimeGeneration>,
    configuration_error: Option<PluginError>,
    active_plugin_hook: Option<PluginId>,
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
        world.init_resource::<time::PresentationTimeRemainder>();
        world.init_resource::<FixedTime>();
        world.init_resource::<RenderTime>();
        world.init_resource::<RuntimeTimeSettings>();
        world.init_resource::<PauseReasonSet>();
        world.init_resource::<PausePolicy>();
        world.init_resource::<EffectivePauseState>();
        #[cfg(feature = "telemetry")]
        world.init_resource::<RuntimeTelemetry>();
        world.init_resource::<ResumeSimulationSettings>();
        world.init_resource::<ResumeSimulationReport>();
        world.insert_resource(SimulationAvailability::Active);
        world.init_resource::<RuntimeFrameStatus>();
        world.init_resource::<AppExitRequests>();
        let reporter = RuntimeFaultReporter::new();
        world.insert_resource(reporter.clone());
        world.insert_resource(FallbackErrorHandler(runtime::handle_execution_error));

        let mut schedules = Schedules::new();
        let mut schedule_execution = HashMap::new();
        for label in built_in_schedules() {
            let mut schedule = Schedule::new(label);
            let execution = execution::ScheduleExecution::new(reporter.clone(), true);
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
        schedules.configure_sets(
            FixedMessageCleanup,
            (FixedMessageCommit::Capture, FixedMessageCommit::Rotate).chain(),
        );
        world.insert_resource(schedules);
        Self {
            close: runtime::Close::default(),
            plugins: Vec::new(),
            schedule_execution,
            message_types: HashSet::new(),
            fixed_message_types: HashSet::new(),
            fixed_checkpoints: Default::default(),
            covered_checkpointable_plugins: HashSet::new(),
            checkpoint_tainted: false,
            fixed_gates: Vec::new(),
            fixed_commits: Vec::new(),
            rollback_messages: Vec::new(),
            clear_fixed_messages: Vec::new(),
            state_drivers: Vec::new(),
            validators: Vec::new(),
            observers: Vec::new(),
            final_deferred: HashMap::new(),
            ambiguity: Default::default(),
            reporter,
            app_id: world.id(),
            config_generation: 0,
            fixed_registration_generation: 0,
            generation: None,
            configuration_error: None,
            active_plugin_hook: None,
            execution_profile: ExecutionProfile::Serial,
            runner: None,
            previous_update: None,
            world,
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Only explicit retirement APIs may retry an incomplete shutdown.
            if self.close.is_open() {
                self.finish_close();
            } else {
                self.drive_close();
            }
        }));
    }
}

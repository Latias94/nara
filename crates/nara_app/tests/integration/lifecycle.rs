use std::{
    any::type_name,
    cell::Cell,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use nara_app::{
    AddPluginsError, App, AppExit, AppExitRequests, CoreStage, FixedCatchUpPolicy, FixedSimSet,
    FixedTime, FixedUpdateSet, FrameCleanup, FrameIntent, Plugin, PluginCategory,
    PluginDeclaration, PluginDefinition, PluginDefinitionId, PluginError, PluginGroup,
    PluginGroupBuilder, PluginId, PluginPlanError, PluginPreflightContext, PluginSchemaProviderId,
    RealTime, RenderTime, RuntimeCandidateRetirementState, RuntimeCloseContext,
    RuntimeCloseParticipant, RuntimeCloseParticipantError, RuntimeCloseParticipantId,
    RuntimeClosePolicy, RuntimeCloseProgress, RuntimeControl, RuntimeControlRequestResult,
    RuntimeFault, RuntimeFaultKind, RuntimeFaultReporter, RuntimeInstance, RuntimeStartError,
    RuntimeState, RuntimeTimeSettings, StartupStage,
};
use nara_ecs::{Commands, Res, ResMut, Resource, World, schedule::IntoScheduleConfigs};

#[derive(Default, Resource)]
struct Trace(Vec<&'static str>);

#[derive(Resource)]
struct Prepared;

#[test]
fn headless_startup_and_exact_steps_share_the_same_world() {
    let mut app = App::new();
    app.init_resource::<Trace>().unwrap();
    app.add_systems(StartupStage::Scene, |mut trace: ResMut<Trace>| {
        trace.0.push("startup")
    })
    .unwrap();
    app.add_systems(CoreStage::TaskUpdate, |mut trace: ResMut<Trace>| {
        trace.0.push("services")
    })
    .unwrap();
    app.add_systems(FrameIntent, |mut trace: ResMut<Trace>| {
        trace.0.push("intent")
    })
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (
            (|mut commands: Commands| commands.insert_resource(Prepared))
                .in_set(FixedUpdateSet::Prepare),
            (|_: Res<Prepared>, mut trace: ResMut<Trace>| trace.0.push("fixed"))
                .in_set(FixedUpdateSet::Simulate),
        ),
    )
    .unwrap();
    app.add_systems(FrameCleanup, |mut trace: ResMut<Trace>| {
        trace.0.push("cleanup")
    })
    .unwrap();
    app.add_systems(CoreStage::Update, |mut exit: ResMut<AppExitRequests>| {
        exit.request_exit()
    })
    .unwrap();
    let step = Duration::from_millis(20);
    assert_eq!(app.step_fixed(step).unwrap().status.fixed_elapsed, step);
    assert_eq!(app.step_fixed(step).unwrap().status.fixed_elapsed, step * 2);
    assert_eq!(
        app.world().resource::<FixedTime>().timestep(),
        FixedTime::DEFAULT_TIMESTEP
    );
    assert_eq!(
        app.world().resource::<Trace>().0,
        [
            "startup", "services", "intent", "fixed", "cleanup", "services", "intent", "fixed",
            "cleanup"
        ]
    );
    assert_eq!(app.run().unwrap(), AppExit::Requested);
    app.finish().unwrap();
}

#[test]
fn exact_and_elapsed_steps_share_the_ordered_simulation_stages() {
    let stages = [
        (FixedSimSet::Input, "input"),
        (FixedSimSet::NavPlan, "nav"),
        (FixedSimSet::GameplayIntent, "gameplay"),
        (FixedSimSet::CharacterMotor, "motor"),
        (FixedSimSet::PhysicsStep, "physics"),
        (FixedSimSet::AnimationSample, "animation"),
        (FixedSimSet::RootMotion, "root motion"),
        (FixedSimSet::TransformCommit, "transform"),
    ];
    for drive in [App::step_fixed, App::update_with_delta] {
        let mut app = App::new();
        app.init_resource::<Trace>().unwrap();
        for (stage, label) in stages.into_iter().rev() {
            app.add_systems(
                CoreStage::FixedUpdate,
                (move |mut trace: ResMut<Trace>| trace.0.push(label)).in_set(stage),
            )
            .unwrap();
        }
        drive(&mut app, FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            app.world().resource::<Trace>().0,
            stages.map(|(_, label)| label)
        );
    }
}

#[test]
fn elapsed_resume_and_exact_stepping_preserve_debt_and_fraction() {
    let step = Duration::from_nanos(10);
    let mut app = App::new();
    app.insert_resource(RuntimeTimeSettings::default().with_time_scale(0.5).unwrap())
        .unwrap();
    app.insert_resource(
        FixedTime::new(step)
            .unwrap()
            .with_max_steps_per_frame(2)
            .unwrap()
            .with_catch_up_policy(FixedCatchUpPolicy::PreserveDebt),
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let frame = runtime
        .drive(Duration::from_nanos(67))
        .unwrap()
        .frame()
        .unwrap();
    assert_eq!(frame.status.fixed_steps, 2);
    assert_eq!(frame.status.fixed_debt, step);
    assert_eq!(frame.status.fixed_remainder, Duration::from_nanos(3));

    assert!(matches!(
        runtime.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Accepted(_)
    ));
    runtime.drive(Duration::ZERO).unwrap();
    let sample = *runtime.world().resource::<RenderTime>();
    let saved = runtime.capture_time_continuation().unwrap();
    assert!(matches!(
        runtime.request_control(RuntimeControl::StepFixedTick),
        RuntimeControlRequestResult::Accepted(_)
    ));
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(runtime.world().resource::<RenderTime>(), &sample);
    assert!(runtime.capture_time_continuation().is_err());
    runtime.drive(Duration::ZERO).unwrap();
    runtime.restore_time_continuation(saved).unwrap();

    assert!(matches!(
        runtime.request_control(RuntimeControl::Resume),
        RuntimeControlRequestResult::Accepted(_)
    ));
    let resumed = runtime
        .drive_elapsed(Duration::from_nanos(80))
        .unwrap()
        .frame()
        .unwrap();
    assert!(resumed.status.simulation_paused);
    assert_eq!(resumed.status.fixed_debt, step);
    let active = runtime
        .drive_elapsed(Duration::from_nanos(1))
        .unwrap()
        .frame()
        .unwrap();
    assert_eq!(active.status.virtual_delta, Duration::from_nanos(1));
    assert_eq!(active.status.fixed_steps, 1);
    assert_eq!(active.status.fixed_remainder, Duration::from_nanos(4));
    runtime.finish().unwrap();
}

const SOURCE: PluginId = PluginId::new("test.source");
const DEPENDENT: PluginId = PluginId::new("test.dependent");
const SCHEMA: PluginSchemaProviderId = PluginSchemaProviderId::new("test.source.schema");

#[derive(Default)]
struct Source;

impl Plugin for Source {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(SOURCE, PluginCategory::Core).provides_schema(&[SCHEMA]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.world_mut()?.resource_mut::<Trace>().0.push("source");
        Ok(())
    }
}

struct Dependent;

impl Plugin for Dependent {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(DEPENDENT, PluginCategory::Runtime).requires_schema(&[SCHEMA]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.world_mut()?.resource_mut::<Trace>().0.push("dependent");
        Ok(())
    }
}

struct SourceGroup;

impl PluginGroup for SourceGroup {
    fn build(self) -> PluginGroupBuilder {
        PluginGroupBuilder::new().add_default::<Source>()
    }
}

#[test]
fn plugin_groups_share_defaults_and_install_schema_providers_first() {
    let mut app = App::new();
    app.init_resource::<Trace>().unwrap();
    let disabled = PluginGroupBuilder::new()
        .add(Dependent)
        .add_group(SourceGroup)
        .disable::<Source>();
    assert_eq!(
        app.add_plugins(disabled).err(),
        Some(AddPluginsError::Plan(PluginPlanError::MissingSchema {
            plugin: DEPENDENT,
            required: SCHEMA,
        }))
    );
    assert!(app.installed_plugins().next().is_none());
    assert!(app.world().resource::<Trace>().0.is_empty());
    app.add_plugins((Dependent, SourceGroup, SourceGroup))
        .unwrap();
    assert_eq!(app.world().resource::<Trace>().0, ["source", "dependent"]);
    assert_eq!(
        app.installed_plugins()
            .map(|plugin| plugin.id)
            .collect::<Vec<_>>(),
        [SOURCE, DEPENDENT]
    );
}

const SETTINGS: PluginId = PluginId::new("test.settings");
const BEFORE_SETTINGS: PluginId = PluginId::new("test.before-settings");
const AFTER_SETTINGS: PluginId = PluginId::new("test.after-settings");
static SETTINGS_DECLARATIONS: AtomicUsize = AtomicUsize::new(0);
static SETTINGS_PREFLIGHTS: AtomicUsize = AtomicUsize::new(0);

struct GroupSettings(&'static str);

impl Default for GroupSettings {
    fn default() -> Self {
        panic!("the replaced default was constructed")
    }
}

impl Plugin for GroupSettings {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(SETTINGS, PluginCategory::Core);
        SETTINGS_DECLARATIONS.fetch_add(1, Ordering::Relaxed);
        &DECLARATION
    }

    fn preflight(&self, context: &PluginPreflightContext<'_>) -> Result<(), PluginError> {
        assert_eq!(
            context
                .entries()
                .iter()
                .map(|entry| entry.plugin_id())
                .collect::<Vec<_>>(),
            [BEFORE_SETTINGS, SETTINGS, AFTER_SETTINGS, SOURCE, DEPENDENT]
        );
        SETTINGS_PREFLIGHTS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.world_mut()?.resource_mut::<Trace>().0.push(self.0);
        Ok(())
    }
}

struct DisabledMember;

impl Default for DisabledMember {
    fn default() -> Self {
        panic!("the disabled default was constructed")
    }
}

impl Plugin for DisabledMember {
    fn declaration() -> &'static PluginDeclaration {
        panic!("the disabled member was declared")
    }

    fn build(&self, _: &mut App) -> Result<(), PluginError> {
        panic!("the disabled member was built")
    }
}

struct SettingsGroup;

impl PluginGroup for SettingsGroup {
    fn build(self) -> PluginGroupBuilder {
        PluginGroupBuilder::new()
            .add_default::<GroupSettings>()
            .add_default::<DisabledMember>()
    }
}

struct SettingsNeighbor<const AFTER: bool>;

impl<const AFTER: bool> Plugin for SettingsNeighbor<AFTER> {
    fn declaration() -> &'static PluginDeclaration {
        const BEFORE_DECLARATION: PluginDeclaration =
            PluginDeclaration::new(BEFORE_SETTINGS, PluginCategory::Core);
        const AFTER_DECLARATION: PluginDeclaration =
            PluginDeclaration::new(AFTER_SETTINGS, PluginCategory::Core);
        if AFTER {
            &AFTER_DECLARATION
        } else {
            &BEFORE_DECLARATION
        }
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let event = if AFTER { "after" } else { "before" };
        app.world_mut()?.resource_mut::<Trace>().0.push(event);
        Ok(())
    }
}

#[test]
fn group_edits_resolve_nested_members_before_declaration_and_preflight() {
    let mut app = App::new();
    app.init_resource::<Trace>().unwrap();
    app.add_plugins(
        PluginGroupBuilder::new()
            .add(Dependent)
            .add_group(SettingsGroup)
            .add_default::<Source>()
            .add_group(SettingsGroup)
            .add_before::<GroupSettings>(SettingsNeighbor::<false>)
            .set(GroupSettings("intermediate"))
            .set(GroupSettings("configured"))
            .disable::<DisabledMember>()
            .add_after::<GroupSettings>(SettingsNeighbor::<true>),
    )
    .unwrap();

    assert_eq!(SETTINGS_DECLARATIONS.load(Ordering::Relaxed), 1);
    assert_eq!(SETTINGS_PREFLIGHTS.load(Ordering::Relaxed), 1);
    assert_eq!(
        app.world().resource::<Trace>().0,
        ["before", "configured", "after", "source", "dependent"]
    );
}

#[test]
fn group_edits_are_scoped_to_their_builder() {
    let mut app = App::new();
    app.init_resource::<Trace>().unwrap();
    for edit in [
        PluginGroupBuilder::new().set(Source),
        PluginGroupBuilder::new().add_before::<Source>(Dependent),
        PluginGroupBuilder::new().add_after::<Source>(Dependent),
    ] {
        assert_eq!(
            app.add_plugins((SourceGroup, edit)).err(),
            Some(AddPluginsError::Plan(PluginPlanError::MissingGroupTarget {
                target: type_name::<Source>(),
            }))
        );
        assert!(app.installed_plugins().next().is_none());
        assert!(app.world().resource::<Trace>().0.is_empty());
    }

    app.add_plugins((
        SourceGroup,
        PluginGroupBuilder::new().disable::<Source>(),
        Dependent,
    ))
    .unwrap();
    assert_eq!(app.world().resource::<Trace>().0, ["source", "dependent"]);
}

#[test]
fn disabling_by_id_removes_nested_and_direct_members_in_builder_order() {
    let mut app = App::new();
    app.init_resource::<Trace>().unwrap();
    let group = PluginGroupBuilder::new()
        .add(SettingsNeighbor::<false>)
        .add_group(SourceGroup)
        .add_definition(PluginDefinition::infallible(
            PluginDefinitionId::new("test.source.unused", 1),
            [],
            || -> Source { panic!("disabled factory was called") },
        ))
        .add(SettingsNeighbor::<true>)
        .disable_id(SOURCE)
        .disable_id(PluginId::new("test.missing"));
    app.add_plugins(group).unwrap();

    assert!(!app.has_plugin(SOURCE));
    assert_eq!(app.world().resource::<Trace>().0, ["before", "after"]);
}

#[test]
fn disabling_an_unknown_id_does_not_declare_a_member_later_disabled_by_type() {
    let mut app = App::new();
    app.init_resource::<Trace>().unwrap();
    let group = PluginGroupBuilder::new()
        .add_default::<DisabledMember>()
        .add(Source)
        .disable_id(PluginId::new("nonexistent"))
        .disable_id(SOURCE)
        .disable::<DisabledMember>()
        .add(Source);
    app.add_plugins(group).unwrap();
    assert_eq!(app.world().resource::<Trace>().0, ["source"]);
}

struct RecursiveGroup;
struct NestedRecursiveGroup;

impl PluginGroup for RecursiveGroup {
    fn build(self) -> PluginGroupBuilder {
        PluginGroupBuilder::new().add_group(NestedRecursiveGroup)
    }
}

impl PluginGroup for NestedRecursiveGroup {
    fn build(self) -> PluginGroupBuilder {
        PluginGroupBuilder::new().add_group(RecursiveGroup)
    }
}

#[test]
fn nested_group_cycles_are_rejected_before_installation() {
    let mut app = App::new();
    assert_eq!(
        app.add_plugins((SourceGroup, RecursiveGroup)).err(),
        Some(AddPluginsError::Plan(PluginPlanError::GroupCycle {
            group: type_name::<RecursiveGroup>(),
        }))
    );
    assert!(app.installed_plugins().next().is_none());
}

struct LocalOwner {
    released: Rc<Cell<bool>>,
    dropped: Rc<Cell<bool>>,
}

impl RuntimeCloseParticipant for LocalOwner {
    fn begin_close(
        &mut self,
        _: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        Ok(RuntimeCloseProgress::Pending)
    }

    fn poll_close(
        &mut self,
        _: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        Ok(if self.released.get() {
            RuntimeCloseProgress::Complete
        } else {
            RuntimeCloseProgress::Pending
        })
    }
}

impl Drop for LocalOwner {
    fn drop(&mut self) {
        self.dropped.set(true);
    }
}

#[test]
fn incomplete_close_retains_the_local_owner_until_retry() {
    let released = Rc::new(Cell::new(false));
    let dropped = Rc::new(Cell::new(false));
    let mut app = App::new();
    app.register_close_participant(
        RuntimeCloseParticipantId::new("test.native"),
        LocalOwner {
            released: released.clone(),
            dropped: dropped.clone(),
        },
    )
    .unwrap();
    let runtime =
        RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
            .unwrap();
    let mut retirement = runtime.finish().unwrap_err();
    assert_eq!(
        retirement.retirement_state(),
        RuntimeCandidateRetirementState::RetirementIncomplete
    );
    assert!(!dropped.get());
    assert_eq!(retirement.close_evidence().pending_participants().len(), 1);
    released.set(true);
    assert_eq!(
        retirement.drive_retirement(),
        RuntimeCandidateRetirementState::Retired
    );
    assert!(!retirement.close_evidence().has_terminal_failure());
    drop(retirement);
    assert!(dropped.get());
}

#[test]
fn startup_teardown_error_retains_the_local_owner_until_retry() {
    let released = Rc::new(Cell::new(false));
    let dropped = Rc::new(Cell::new(false));
    let mut app = App::new();
    app.register_close_participant(
        RuntimeCloseParticipantId::new("test.native"),
        LocalOwner {
            released: released.clone(),
            dropped: dropped.clone(),
        },
    )
    .unwrap();
    let detail = nara_app::RuntimeFaultDetail::new(
        "startup-failed",
        "Startup system failed",
        "test.lifecycle",
    )
    .unwrap();
    app.add_systems(
        StartupStage::Core,
        move || -> Result<(), bevy_ecs::error::BevyError> { Err(detail.into_bevy_error()) },
    )
    .unwrap();

    let error =
        RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
            .unwrap_err();
    let RuntimeStartError::Retirement {
        startup,
        mut retirement,
    } = error
    else {
        panic!("startup must return its pending retirement");
    };
    assert_eq!(startup.runtime_fault_detail(), Some(detail));
    assert_eq!(
        retirement.retirement_state(),
        RuntimeCandidateRetirementState::RetirementIncomplete
    );
    assert!(!dropped.get());
    released.set(true);
    assert_eq!(
        retirement.drive_retirement(),
        RuntimeCandidateRetirementState::Retired
    );
    drop(retirement);
    assert!(dropped.get());
}

#[test]
fn driver_receives_completed_work_before_following_the_first_fault() {
    let mut runtime = RuntimeInstance::start(App::new()).unwrap();
    let fault = RuntimeFault::engine(RuntimeFaultKind::RequiredService, "test.scope");
    let done = runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world: &mut World| {
                assert!(
                    world
                        .resource::<RuntimeFaultReporter>()
                        .report(fault.clone())
                );
                42
            })
        })
        .unwrap();
    assert_eq!(done.output, 42);
    assert_eq!(done.post_operation_fault, Some(fault.clone()));
    assert_eq!(runtime.state(), RuntimeState::Faulted);
    assert_eq!(runtime.world().resource::<RealTime>().frame, 0);
    assert_eq!(runtime.drive(Duration::ZERO).unwrap_err().fault(), &fault);
    runtime.finish().unwrap();
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn bevy_task_handles_deliver_results_and_cancel_owned_work() {
    use std::{future::pending, sync::mpsc};

    struct OnDrop(mpsc::Sender<()>);

    impl Drop for OnDrop {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    let ready = nara_app::tasks::async_compute_pool().spawn(async { 42 });
    assert_eq!(bevy_tasks::block_on(ready), 42);
    let (released, release) = mpsc::channel();
    let (started, start) = mpsc::channel();
    let guard = OnDrop(released);
    let running = nara_app::tasks::io_pool().spawn(async move {
        started.send(()).unwrap();
        pending::<()>().await;
        drop(guard);
    });
    let timeout = Duration::from_secs(2);
    start.recv_timeout(timeout).unwrap();
    drop(running);
    release.recv_timeout(timeout).unwrap();
}

#[test]
fn dropping_timed_out_retirement_does_not_retry_close() {
    struct Pending(Rc<Cell<u32>>);
    impl RuntimeCloseParticipant for Pending {
        fn begin_close(
            &mut self,
            _: &mut RuntimeCloseContext<'_>,
        ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
            Ok(RuntimeCloseProgress::Pending)
        }
        fn poll_close(
            &mut self,
            _: &mut RuntimeCloseContext<'_>,
        ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
            self.0.set(self.0.get() + 1);
            Ok(RuntimeCloseProgress::Pending)
        }
    }
    let polls = Rc::new(Cell::new(0));
    let mut app = App::new();
    app.register_close_participant(
        RuntimeCloseParticipantId::new("test.pending"),
        Pending(polls.clone()),
    )
    .unwrap();
    let runtime =
        RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
            .unwrap();
    let retirement = runtime.finish().unwrap_err();
    let before = polls.get();
    drop(retirement);
    assert_eq!(polls.get(), before);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn dropping_open_app_drives_queued_work_to_completion() {
    struct Pending(Rc<Cell<u32>>);
    impl RuntimeCloseParticipant for Pending {
        fn begin_close(
            &mut self,
            _: &mut RuntimeCloseContext<'_>,
        ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
            Ok(RuntimeCloseProgress::Pending)
        }
        fn poll_close(
            &mut self,
            _: &mut RuntimeCloseContext<'_>,
        ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
            self.0.set(self.0.get() + 1);
            if self.0.get() == 3 {
                return Ok(RuntimeCloseProgress::Complete);
            }
            Ok(RuntimeCloseProgress::Pending)
        }
    }
    let polls = Rc::new(Cell::new(0));
    let mut app = App::new();
    app.register_close_participant(
        RuntimeCloseParticipantId::new("test.pending"),
        Pending(polls.clone()),
    )
    .unwrap();
    drop(app);
    assert_eq!(polls.get(), 3);
}

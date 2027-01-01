use std::{num::NonZeroU32, time::Duration};

use nara_app::{
    App, AppExit, AppExitRequests, CoreStage, ExecutionProfile, FixedPreStep, FixedTime,
    FrameIntent, NextState, OnEnter, OnExit, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RealTime, RuntimeCommandsExt, RuntimeFaultDetail, RuntimeFaultKind,
    RuntimeFaultReporter, RuntimeInstance, RuntimeScheduleError, ScheduleGraphError,
    StateTransition, VirtualTime,
};
use nara_ecs::{
    Commands, Res, ResMut, Resource, ScheduleLabel, World,
    bevy_ecs::{
        error::BevyError,
        prelude::{Event, On},
    },
    schedule::IntoScheduleConfigs,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ScheduleLabel)]
enum Custom {
    Outer,
    Inner,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Flow {
    #[default]
    Ready,
    Started,
}

#[derive(Resource, Default)]
struct Calls(Vec<&'static str>);

fn mark(label: &'static str) -> impl Fn(ResMut<Calls>) {
    move |mut calls| calls.0.push(label)
}

#[test]
fn world_commands_and_managed_custom_schedules_share_system_state() {
    let mut app = App::new();
    app.init_resource::<Calls>().unwrap();
    app.add_systems(Custom::Outer, |mut commands: Commands| {
        commands.run_schedule(Custom::Inner);
    })
    .unwrap();
    app.add_systems(
        Custom::Inner,
        (
            |mut count: nara_ecs::Local<u32>, mut calls: ResMut<Calls>| {
                *count += 1;
                calls.0.push(if *count == 1 { "first" } else { "again" });
            },
            |world: &mut World| assert!(world.try_run_schedule(Custom::Inner).is_err()),
        ),
    )
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(matches!(
        app.add_systems(Custom::Inner, || {}),
        Err(PluginError::AppSealed)
    ));
    app.world_mut()
        .unwrap()
        .try_run_schedule(Custom::Inner)
        .unwrap();

    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.run_schedule(Custom::Outer).unwrap();
    runtime.run_schedule(Custom::Inner).unwrap();
    assert_eq!(
        runtime.world().resource::<Calls>().0,
        ["first", "again", "again"]
    );
    runtime.finish().unwrap();
}

#[test]
fn only_the_state_driver_can_run_registered_entry_and_exit_hooks() {
    let mut app = App::new();
    app.init_resource::<Calls>().unwrap();
    app.init_state::<Flow>().unwrap();
    app.add_systems(OnEnter(Flow::Ready), mark("entered ready"))
        .unwrap();
    app.add_systems(OnExit(Flow::Ready), mark("exited ready"))
        .unwrap();
    app.add_systems(OnEnter(Flow::Started), mark("entered started"))
        .unwrap();
    app.add_systems(Custom::Outer, |mut commands: Commands| {
        commands.run_schedule(OnExit(Flow::Ready));
        commands.run_schedule(OnEnter(Flow::Started));
    })
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();

    for label in [
        OnEnter(Flow::Started).intern(),
        OnExit(Flow::Ready).intern(),
    ] {
        assert_eq!(
            runtime.run_schedule(label).unwrap_err(),
            RuntimeScheduleError::BuiltIn { schedule: label }
        );
    }
    runtime.run_schedule(Custom::Outer).unwrap();
    assert_eq!(runtime.world().resource::<Calls>().0, ["entered ready"]);
    runtime
        .apply_command(|world: &mut World| {
            world.resource_mut::<NextState<Flow>>().set(Flow::Started)
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(
        runtime.world().resource::<Calls>().0,
        ["entered ready", "exited ready", "entered started"]
    );
    runtime.finish().unwrap();
}

#[derive(Event)]
struct FaultEvent;

fn detail() -> RuntimeFaultDetail {
    RuntimeFaultDetail::new("test-failure", "The test callback failed", "test.runtime").unwrap()
}

fn fail() -> Result<(), BevyError> {
    Err(detail().into_bevy_error())
}

struct IgnoreEcsErrors;

impl Plugin for IgnoreEcsErrors {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("test.ignore-ecs-errors"),
            PluginCategory::Core,
        );
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        use nara_ecs::bevy_ecs::error::{FallbackErrorHandler, ignore};
        app.insert_resource(FallbackErrorHandler(ignore))?;
        Ok(())
    }
}

fn check_fault_stops_stage(profile: ExecutionProfile, kind: RuntimeFaultKind) {
    let mut app = App::new();
    app.init_resource::<Calls>().unwrap();
    app.set_execution_profile(profile).unwrap();
    app.add_plugin(IgnoreEcsErrors).unwrap();
    app.add_systems(CoreStage::Update, mark("later stage"))
        .unwrap();
    match kind {
        RuntimeFaultKind::System => {
            app.add_systems(CoreStage::PreUpdate, (fail, mark("dependent")).chain())
                .unwrap();
        }
        RuntimeFaultKind::RunCondition => {
            let condition = || -> Result<bool, BevyError> { Err(detail().into_bevy_error()) };
            app.add_systems(
                CoreStage::PreUpdate,
                (mark("gated").run_if(condition), mark("dependent")).chain(),
            )
            .unwrap();
        }
        RuntimeFaultKind::Command => {
            let enqueue = |mut commands: Commands| {
                commands.queue(|_: &mut World| fail());
                commands.queue_runtime_command(|world: &mut World| {
                    world.resource_mut::<Calls>().0.push("active flush");
                    Ok(())
                });
            };
            app.add_systems(CoreStage::PreUpdate, (enqueue, mark("dependent")).chain())
                .unwrap();
        }
        RuntimeFaultKind::Observer => {
            app.add_observer(|_: On<FaultEvent>, mut commands: Commands| {
                commands.queue(|world: &mut World| {
                    world.resource_mut::<Calls>().0.push("observer deferred")
                });
                fail()
            })
            .unwrap();
            let trigger = |mut commands: Commands| commands.trigger(FaultEvent);
            app.add_systems(CoreStage::PreUpdate, (trigger, mark("dependent")).chain())
                .unwrap();
        }
        _ => unreachable!("expected an ECS fault kind"),
    }
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let error = runtime.drive(FixedTime::DEFAULT_TIMESTEP).unwrap_err();
    assert_eq!(error.fault().kind(), kind);
    assert_eq!(error.fault().detail(), Some(detail()));
    assert!(runtime.world().resource::<Calls>().0.is_empty());
    assert_eq!(runtime.drive(Duration::ZERO).unwrap_err(), error);
    runtime.finish().unwrap();
}

#[test]
fn serial_ecs_errors_stop_scheduled_work_and_preserve_typed_faults() {
    for kind in [
        RuntimeFaultKind::System,
        RuntimeFaultKind::RunCondition,
        RuntimeFaultKind::Command,
        RuntimeFaultKind::Observer,
    ] {
        check_fault_stops_stage(ExecutionProfile::Serial, kind);
    }
}

#[test]
#[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
fn parallel_ecs_errors_stop_scheduled_work_and_preserve_typed_faults() {
    for kind in [
        RuntimeFaultKind::System,
        RuntimeFaultKind::RunCondition,
        RuntimeFaultKind::Command,
        RuntimeFaultKind::Observer,
    ] {
        check_fault_stops_stage(ExecutionProfile::Parallel, kind);
    }
}

#[derive(Resource, Default)]
struct ClockReads(Vec<(&'static str, u64, Duration, Duration, u32)>);

fn read_tick(label: &'static str) -> impl Fn(Res<FixedTime>, ResMut<ClockReads>) {
    move |fixed, mut reads| {
        reads.0.push((
            label,
            fixed.tick(),
            fixed.delta(),
            fixed.elapsed(),
            fixed.steps_this_frame(),
        ))
    }
}

#[test]
fn elapsed_and_exact_frames_advance_after_intent_and_settle_at_the_exit_tick() {
    let step = Duration::from_millis(20);
    for frame in 0..3 {
        let mut app = App::new();
        app.insert_resource(FixedTime::new(step).unwrap()).unwrap();
        app.init_resource::<ClockReads>().unwrap();
        app.add_systems(FrameIntent, read_tick("intent")).unwrap();
        app.add_systems(StateTransition, read_tick("transition"))
            .unwrap();
        app.add_systems(
            CoreStage::FixedUpdate,
            (read_tick("fixed"), |mut exit: ResMut<AppExitRequests>| {
                exit.request_exit()
            })
                .chain(),
        )
        .unwrap();
        let outcome = match frame {
            0 => app.step_fixed(step),
            1 => app.step_fixed_batch(step, NonZeroU32::new(3).unwrap()),
            _ => app.update_with_delta(step * 3),
        }
        .unwrap();
        assert_eq!(outcome.exit, Some(AppExit::Requested));
        assert_eq!(outcome.status.fixed_steps, 1);
        assert_eq!(
            app.world().resource::<ClockReads>().0,
            [
                ("intent", 0, Duration::ZERO, Duration::ZERO, 0),
                ("transition", 0, Duration::ZERO, Duration::ZERO, 0),
                ("fixed", 1, step, step, 1),
            ]
        );
        // An elapsed frame still accounts for the host interval. Exact batches only account
        // for the ticks that ran and leave any preexisting catch-up debt alone.
        let expected_delta = if frame == 2 { step * 3 } else { step };
        assert_eq!(outcome.status.real_delta, expected_delta);
        assert_eq!(outcome.status.virtual_delta, expected_delta);
        assert_eq!(app.world().resource::<RealTime>().elapsed, expected_delta);
        assert_eq!(
            app.world().resource::<VirtualTime>().elapsed,
            expected_delta
        );
    }
}

#[test]
fn native_commands_cannot_run_fixed_stage_outside_driver() {
    let mut app = App::new();
    app.init_resource::<Calls>().unwrap();
    app.add_systems(CoreStage::FixedUpdate, mark("fixed"))
        .unwrap();
    app.add_systems(CoreStage::Update, |mut commands: Commands| {
        commands.run_schedule(CoreStage::FixedUpdate)
    })
    .unwrap();
    app.add_systems(CoreStage::First, |mut commands: Commands| {
        commands.run_schedule(CoreStage::FixedUpdate)
    })
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<Calls>().0.is_empty());
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_app::RuntimeTimeSettings>()
        .set_paused(true);
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(app.world().resource::<Calls>().0.is_empty());
}

#[test]
fn missing_fixed_schedule_faults_without_counting_a_tick() {
    for started in [false, true] {
        let mut app = App::new();
        app.init_resource::<Calls>().unwrap();
        app.add_systems(FixedPreStep, mark("input")).unwrap();
        if started {
            app.update_with_delta(Duration::ZERO).unwrap();
        }
        app.world_mut()
            .unwrap()
            .resource_mut::<nara_ecs::bevy_ecs::schedule::Schedules>()
            .remove(CoreStage::FixedUpdate)
            .unwrap();
        let error = app
            .update_with_delta(FixedTime::DEFAULT_TIMESTEP)
            .unwrap_err();
        let fault = app.world().resource::<RuntimeFaultReporter>().fault();
        let plugin_error = error
            .plugin_error()
            .or_else(|| fault.as_ref()?.app_error()?.plugin_error());
        assert_eq!(
            plugin_error,
            Some(&PluginError::ScheduleGraph(ScheduleGraphError::Missing {
                schedule: CoreStage::FixedUpdate.intern(),
            }))
        );
        let fixed = app.world().resource::<FixedTime>();
        assert_eq!(fixed.tick(), 0);
        assert_eq!(fixed.elapsed(), Duration::ZERO);
        assert!(app.world().resource::<Calls>().0.is_empty());
    }
}

#[test]
fn tick_hooks_cannot_remove_or_replace_the_running_fixed_schedule() {
    use nara_app::FixedUpdateSet;
    use nara_ecs::bevy_ecs::schedule::Schedules;

    let mut app = App::new();
    app.init_resource::<Calls>().unwrap();
    app.insert_fixed_state(Flow::Ready).unwrap();
    app.add_systems(FixedPreStep, |world: &mut World| {
        world.resource_mut::<Calls>().0.push("input");
        let removed = world
            .resource_mut::<Schedules>()
            .remove(CoreStage::FixedUpdate);
        assert!(removed.is_none());
        world.resource_mut::<NextState<Flow>>().set(Flow::Started);
    })
    .unwrap();
    app.add_systems(OnEnter(Flow::Started), |world: &mut World| {
        world.resource_mut::<Calls>().0.push("entered");
        // Inserting a cyclic replacement cannot change the schedule held by the driver.
        world.resource_mut::<Schedules>().configure_sets(
            CoreStage::FixedUpdate,
            (
                FixedUpdateSet::Prepare.before(FixedUpdateSet::Finalize),
                FixedUpdateSet::Finalize.before(FixedUpdateSet::Prepare),
            ),
        );
    })
    .unwrap();
    app.add_systems(CoreStage::FixedUpdate, mark("fixed"))
        .unwrap();

    let step = FixedTime::DEFAULT_TIMESTEP;
    assert_eq!(app.step_fixed(step).unwrap().status.fixed_tick, 1);
    assert_eq!(app.step_fixed(step).unwrap().status.fixed_tick, 2);
    assert_eq!(
        app.world().resource::<Calls>().0,
        ["input", "entered", "fixed", "input", "fixed"]
    );
    assert!(app.get_schedule(CoreStage::FixedUpdate).is_some());
}

#[test]
fn a_fixed_state_hook_error_restores_the_held_schedule() {
    let mut app = App::new();
    app.init_resource::<Calls>().unwrap();
    app.insert_fixed_state(Flow::Ready).unwrap();
    app.add_systems(FixedPreStep, |mut next: ResMut<NextState<Flow>>| {
        next.set(Flow::Started);
    })
    .unwrap();
    app.add_systems(OnEnter(Flow::Started), fail).unwrap();
    app.add_systems(CoreStage::FixedUpdate, mark("fixed"))
        .unwrap();

    let error = app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap_err();
    assert_eq!(error.runtime_fault_detail(), Some(detail()));
    assert!(app.world().resource::<Calls>().0.is_empty());
    assert!(app.get_schedule(CoreStage::FixedUpdate).is_some());
}

#[test]
fn raw_world_trigger_reports_to_its_observer_owner_inside_another_app() {
    let mut owner = App::new();
    owner.add_observer(|_: On<FaultEvent>| fail()).unwrap();
    owner.update_with_delta(Duration::ZERO).unwrap();
    let mut other = RuntimeInstance::start(App::new()).unwrap();
    other
        .with_driver_scope(|_| owner.world_mut().unwrap().trigger(FaultEvent))
        .unwrap();
    assert!(other.fault().is_none());
    assert_eq!(
        owner
            .world()
            .resource::<nara_app::RuntimeFaultReporter>()
            .fault()
            .unwrap()
            .kind(),
        RuntimeFaultKind::Observer
    );
    other.finish().unwrap();
}

#[test]
fn native_dispatch_skips_appended_and_prebuilt_lifecycle_systems() {
    use nara_ecs::bevy_ecs::schedule::{Schedule, Schedules};
    let mut app = App::new();
    app.init_resource::<Calls>().unwrap();
    app.init_state::<Flow>().unwrap();
    let label = OnEnter(Flow::Started);
    let world = app.world_mut().unwrap();
    let mut schedule = Schedule::new(label.clone());
    schedule.add_systems(mark("prebuilt"));
    schedule.initialize(world).unwrap();
    world.resource_mut::<Schedules>().insert(schedule);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<Schedules>()
        .add_systems(label.clone(), mark("appended"));
    world.try_run_schedule(label).unwrap();
    assert!(world.resource::<Calls>().0.is_empty());
}

#[test]
fn runtime_graph_cycle_is_a_typed_fault_and_does_not_enter_fixed_tick() {
    use nara_app::FixedUpdateSet;
    use nara_ecs::bevy_ecs::schedule::Schedules;
    let mut app = App::new();
    app.init_resource::<Calls>().unwrap();
    app.add_systems(FixedPreStep, mark("input")).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<Schedules>()
        .configure_sets(
            CoreStage::FixedUpdate,
            FixedUpdateSet::Finalize.before(FixedUpdateSet::Prepare),
        );
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let error = runtime.drive(FixedTime::DEFAULT_TIMESTEP).unwrap_err();
    assert!(matches!(error.fault().app_error().unwrap().plugin_error(),
        Some(PluginError::ScheduleGraph(ScheduleGraphError::BuildFailed { schedule, .. }))
            if *schedule == CoreStage::FixedUpdate.intern()
    ));
    let fixed = runtime.world().resource::<FixedTime>();
    assert_eq!(fixed.tick(), 0);
    assert_eq!(fixed.elapsed(), Duration::ZERO);
    assert!(runtime.world().resource::<Calls>().0.is_empty());
    runtime.finish().unwrap();
}

#[test]
fn unpausing_through_a_command_settles_only_the_previous_interval_as_paused() {
    use nara_app::{RuntimeState, RuntimeTimeSettings};
    let mut app = App::new();
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime
        .apply_command(|world: &mut World| {
            world
                .resource_mut::<RuntimeTimeSettings>()
                .set_paused(false);
        })
        .unwrap();
    let step = FixedTime::DEFAULT_TIMESTEP;
    let settled = runtime.drive_elapsed(step).unwrap();
    assert_eq!(settled.state(), RuntimeState::Paused);
    assert_eq!(
        settled.frame().unwrap().status.virtual_delta,
        Duration::ZERO
    );
    let active = runtime.drive_elapsed(step).unwrap();
    assert_eq!(active.state(), RuntimeState::Running);
    assert_eq!(active.frame().unwrap().status.virtual_delta, step);
    assert_eq!(active.frame().unwrap().status.fixed_steps, 1);
    runtime.finish().unwrap();
}

#[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
#[test]
fn parallel_errors_from_preinitialized_graphs_and_compiled_schedules_are_managed() {
    use nara_ecs::bevy_ecs::schedule::{Schedule, Schedules};
    for compiled in [false, true] {
        let mut app = App::new();
        app.set_execution_profile(ExecutionProfile::Parallel)
            .unwrap();
        app.init_resource::<Calls>().unwrap();
        let world = app.world_mut().unwrap();
        let mut schedule = Schedule::new(CoreStage::Update);
        schedule.add_systems((|_: Res<Calls>| fail(), mark("after error")).chain());
        if compiled {
            schedule.initialize(world).unwrap();
        } else {
            schedule.graph_mut().initialize(world);
        }
        world.resource_mut::<Schedules>().insert(schedule);
        let error = app.update_with_delta(Duration::ZERO).unwrap_err();
        assert_eq!(error.runtime_fault_detail(), Some(detail()));
        assert_eq!(
            app.world()
                .resource::<RuntimeFaultReporter>()
                .fault()
                .unwrap()
                .kind(),
            RuntimeFaultKind::System
        );
        assert!(app.world().resource::<Calls>().0.is_empty());
    }
}

const EXECUTION_PROFILES: &[ExecutionProfile] = &[
    ExecutionProfile::Serial,
    #[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
    ExecutionProfile::Parallel,
];

#[test]
fn compiled_replacement_after_startup_stops_at_the_first_fault() {
    use nara_ecs::bevy_ecs::schedule::{Schedule, Schedules};
    for &profile in EXECUTION_PROFILES {
        let mut app = App::new();
        app.set_execution_profile(profile).unwrap();
        app.init_resource::<Calls>().unwrap();
        app.initialize_simulation().unwrap();
        let mut runtime = RuntimeInstance::start(app).unwrap();
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let mut schedule = Schedule::new(CoreStage::Update);
                    schedule.add_systems((|_: Res<Calls>| fail(), mark("after error")).chain());
                    schedule.initialize(world).unwrap();
                    assert!(!schedule.is_changed());
                    world.resource_mut::<Schedules>().insert(schedule);
                });
            })
            .unwrap();
        let error = runtime.drive(Duration::ZERO).unwrap_err();
        assert_eq!(error.fault().kind(), RuntimeFaultKind::System);
        assert_eq!(error.fault().detail(), Some(detail()));
        assert!(runtime.world().resource::<Calls>().0.is_empty());
        runtime.finish().unwrap();
    }
}

#[test]
fn compiled_lifecycle_replacement_requires_a_driver_permit_after_startup() {
    use nara_ecs::bevy_ecs::schedule::{Schedule, Schedules};
    for &profile in EXECUTION_PROFILES {
        for inspect in [false, true] {
            let mut app = App::new();
            app.set_execution_profile(profile).unwrap();
            app.init_resource::<Calls>().unwrap();
            app.add_systems(CoreStage::PreUpdate, |world: &mut World| {
                world.run_schedule(CoreStage::Update);
                assert!(world.resource::<Calls>().0.is_empty());
            })
            .unwrap();
            app.initialize_simulation().unwrap();
            let world = app.world_mut().unwrap();
            let mut schedule = Schedule::new(CoreStage::Update);
            schedule.add_systems(mark("update"));
            schedule.initialize(world).unwrap();
            assert!(!schedule.is_changed());
            world.resource_mut::<Schedules>().insert(schedule);
            if inspect {
                app.inspect_schedule(CoreStage::Update).unwrap();
            } else {
                app.world_mut().unwrap().run_schedule(CoreStage::Update);
            }
            app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(app.world().resource::<Calls>().0, ["update"]);
        }
    }
}

#[test]
fn raw_observer_binds_its_owner_even_outside_a_schedule() {
    use nara_ecs::bevy_ecs::observer::Observer;
    let mut app = App::new();
    app.add_observer(Observer::new(|_: On<FaultEvent>| fail()))
        .unwrap();
    app.initialize_simulation().unwrap();
    let mut other = RuntimeInstance::start(App::new()).unwrap();
    other
        .with_driver_scope(|_| app.world_mut().unwrap().trigger(FaultEvent))
        .unwrap();
    assert!(other.fault().is_none());
    let fault = app
        .world()
        .resource::<RuntimeFaultReporter>()
        .fault()
        .unwrap();
    assert_eq!(fault.kind(), RuntimeFaultKind::Observer);
    assert_eq!(fault.detail(), Some(detail()));
}

#[test]
fn simulation_cleanup_preserves_the_inner_error_and_removes_the_marker() {
    let mut app = App::new();
    app.on_fixed_commit(|world| {
        world.remove_resource::<FixedTime>();
        world.remove_resource::<AppExitRequests>();
    });
    app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
        .unwrap_err();
    let fault = app
        .world()
        .resource::<RuntimeFaultReporter>()
        .fault()
        .unwrap();
    assert_eq!(
        fault.app_error(),
        Some(&nara_app::AppRunError::Time {
            error: nara_app::TimeFrameError::MissingResource {
                resource: std::any::type_name::<AppExitRequests>(),
            },
        })
    );
    assert!(!app.world().contains_resource::<nara_app::FixedSimulation>());
}

#[test]
fn panic_in_commit_removes_simulation_marker() {
    let mut app = App::new();
    app.on_fixed_commit(|_| panic!("commit failed"));
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
        ))
        .is_err()
    );
    assert!(!app.world().contains_resource::<nara_app::FixedSimulation>());
}

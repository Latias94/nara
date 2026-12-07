use std::{num::NonZeroU32, time::Duration};

use nara_app::{
    App, AppExit, AppExitRequests, CoreStage, ExecutionProfile, FixedTime, FrameIntent, NextState,
    OnEnter, OnExit, PluginError, RealTime, RuntimeFaultDetail, RuntimeFaultKind, RuntimeInstance,
    RuntimeScheduleError, StateTransition, VirtualTime,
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

fn check_fault_stops_stage(profile: ExecutionProfile, kind: RuntimeFaultKind) {
    let mut app = App::new();
    app.init_resource::<Calls>().unwrap();
    app.set_execution_profile(profile).unwrap();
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
                commands.queue(|world: &mut World| {
                    world.resource_mut::<Calls>().0.push("active flush")
                });
            };
            app.add_systems(CoreStage::PreUpdate, (enqueue, mark("dependent")).chain())
                .unwrap();
        }
        RuntimeFaultKind::Observer => {
            app.add_observer(|_: On<FaultEvent>| fail()).unwrap();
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
    let expected: &[_] = if kind == RuntimeFaultKind::Command {
        &["active flush"]
    } else {
        &[]
    };
    assert_eq!(runtime.world().resource::<Calls>().0, expected);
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

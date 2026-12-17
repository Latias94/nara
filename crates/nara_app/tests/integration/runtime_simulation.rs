use std::{any::type_name, time::Duration};

use nara_app::{
    App, AppRunError, CoreStage, FixedCheckpointError, FixedTime, FixedTimeError, RuntimeControl,
    RuntimeControlRequestResult, RuntimeControlStatus, RuntimeFaultReporter, RuntimeInstance,
    RuntimeState, RuntimeTimeSettings, StartupStage, TimeFrameError,
};
use nara_ecs::{
    ResMut, Resource,
    bevy_ecs::message::{Message, Messages},
};

#[test]
fn missing_rollback_message_buffer_rejects_the_checkpoint_without_mutating_the_timeline() {
    #[derive(Clone, Message)]
    struct RollbackMessage;

    #[derive(Message)]
    struct OtherMessage;

    let mut app = App::new();
    app.add_rollback_message::<RollbackMessage>()
        .unwrap()
        .add_fixed_message::<OtherMessage>()
        .unwrap();
    let original = app
        .world_mut()
        .unwrap()
        .write_message(RollbackMessage)
        .unwrap();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
        .unwrap();
    let world = app.world_mut().unwrap();
    world.write_message(OtherMessage).unwrap();
    let removed = world
        .remove_resource::<Messages<RollbackMessage>>()
        .unwrap();
    let mut cursor = removed.get_cursor_current();

    let expected = FixedCheckpointError::MissingMessageBuffer {
        message: type_name::<RollbackMessage>(),
    };
    assert_eq!(app.capture_fixed_timeline().err(), Some(expected));
    assert_eq!(app.restore_fixed_timeline(&checkpoint), Err(expected));
    assert_eq!(app.world().resource::<FixedTime>().tick(), 1);
    assert_eq!(app.world().resource::<Messages<OtherMessage>>().len(), 1);

    app.world_mut().unwrap().insert_resource(removed);
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(app.world().resource::<FixedTime>().tick(), 0);
    let messages = app.world().resource::<Messages<RollbackMessage>>();
    let mut replayed = cursor.read_with_id(messages);
    assert!(replayed.next().unwrap().1.id > original.id);
    assert!(replayed.next().is_none());
}

#[test]
fn zero_fixed_simulation_step_does_not_start_or_poison_the_app() {
    #[derive(Default, Resource)]
    struct Starts(u32);

    let mut app = App::new();
    app.init_resource::<Starts>()
        .unwrap()
        .add_systems(StartupStage::Core, |mut starts: ResMut<Starts>| {
            starts.0 += 1
        })
        .unwrap();
    assert_eq!(
        app.step_fixed_simulation(Duration::ZERO).unwrap_err(),
        AppRunError::Time {
            error: TimeFrameError::Fixed(FixedTimeError::ZeroStep),
        }
    );
    assert_eq!(app.world().resource::<Starts>().0, 0);
    assert!(
        app.world()
            .resource::<RuntimeFaultReporter>()
            .fault()
            .is_none()
    );

    let outcome = app
        .step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
        .unwrap();
    assert_eq!(outcome.status.fixed_tick, 1);
    assert_eq!(app.world().resource::<Starts>().0, 1);
}

fn startup_pause_fixture(configured: bool, startup: Option<bool>) -> RuntimeInstance {
    let mut app = App::new();
    app.insert_resource(RuntimeTimeSettings::default().with_paused(configured))
        .unwrap();
    if let Some(paused) = startup {
        app.add_systems(
            StartupStage::Core,
            move |mut settings: ResMut<RuntimeTimeSettings>| settings.set_paused(paused),
        )
        .unwrap();
    }
    RuntimeInstance::start(app).unwrap()
}

#[test]
fn configured_pause_survives_managed_start() {
    let mut runtime = startup_pause_fixture(true, None);
    assert_eq!(runtime.state(), RuntimeState::Paused);
    let frame = runtime
        .drive(FixedTime::DEFAULT_TIMESTEP)
        .unwrap()
        .frame()
        .unwrap();
    assert_eq!(frame.status.fixed_steps, 0);
    runtime.finish().unwrap();
}

#[test]
fn the_startup_schedule_sets_the_initial_runtime_mode() {
    for (configured, startup, expected) in [
        (false, true, RuntimeState::Paused),
        (true, false, RuntimeState::Running),
    ] {
        let mut runtime = startup_pause_fixture(configured, Some(startup));
        assert_eq!(runtime.state(), expected);
        assert_eq!(
            runtime.world().resource::<RuntimeTimeSettings>().paused(),
            startup
        );
        let frame = runtime
            .drive(FixedTime::DEFAULT_TIMESTEP)
            .unwrap()
            .frame()
            .unwrap();
        assert_eq!(frame.status.fixed_steps, u32::from(!startup));
        runtime.finish().unwrap();
    }
}

#[derive(Default, Resource)]
struct Stages(Vec<CoreStage>);

fn app_with_stage_trace() -> App {
    let mut app = App::new();
    app.init_resource::<Stages>().unwrap();
    for stage in CoreStage::ALL {
        app.add_systems(stage, move |mut trace: ResMut<Stages>| trace.0.push(stage))
            .unwrap();
    }
    app
}

const PAUSED_STAGES: &[CoreStage] = &[
    CoreStage::First,
    CoreStage::TaskUpdate,
    CoreStage::Extract,
    CoreStage::Prepare,
    CoreStage::Queue,
    CoreStage::Sort,
    CoreStage::Render,
    CoreStage::Cleanup,
    CoreStage::Last,
];

#[test]
fn headless_settings_pause_skips_simulation_stages() {
    let mut app = app_with_stage_trace();
    app.insert_resource(RuntimeTimeSettings::default().with_paused(true))
        .unwrap();

    let frame = app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(frame.status.simulation_paused);
    assert_eq!(app.world().resource::<Stages>().0, PAUSED_STAGES);
}

#[test]
fn zero_time_scale_keeps_update_running_without_fixed_ticks() {
    let mut app = app_with_stage_trace();
    app.insert_resource(RuntimeTimeSettings::default().with_time_scale(0.0).unwrap())
        .unwrap();
    let frame = app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(!frame.status.simulation_paused);
    assert_eq!(frame.status.virtual_delta, Duration::ZERO);
    assert_eq!(frame.status.fixed_steps, 0);
    let stages = &app.world().resource::<Stages>().0;
    assert!(stages.contains(&CoreStage::Update));
}

#[test]
fn managed_settings_and_host_controls_gate_the_same_frame_stages() {
    let mut runtime = RuntimeInstance::start(app_with_stage_trace()).unwrap();
    runtime
        .apply_command(|world: &mut nara_ecs::World| {
            world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
        })
        .unwrap();

    let outcome = runtime.drive(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(outcome.state(), RuntimeState::Paused);
    assert_eq!(runtime.state(), RuntimeState::Paused);
    assert!(outcome.frame().unwrap().status.simulation_paused);
    assert_eq!(runtime.world().resource::<Stages>().0, PAUSED_STAGES);

    let RuntimeControlRequestResult::Accepted(ticket) =
        runtime.request_control(RuntimeControl::Resume)
    else {
        panic!("settings pause must allow a host resume");
    };
    let outcome = runtime.drive_elapsed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(outcome.state(), RuntimeState::Paused);
    assert!(outcome.frame().unwrap().status.simulation_paused);
    assert_eq!(
        &runtime.world().resource::<Stages>().0[PAUSED_STAGES.len()..],
        PAUSED_STAGES
    );
    assert_eq!(
        runtime.control_status(ticket),
        Some(RuntimeControlStatus::Applied)
    );

    let outcome = runtime.drive_elapsed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(outcome.state(), RuntimeState::Running);
    assert!(!outcome.frame().unwrap().status.simulation_paused);

    let RuntimeControlRequestResult::Accepted(ticket) =
        runtime.request_control(RuntimeControl::Pause)
    else {
        panic!("running runtime must allow a host pause");
    };
    let outcome = runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(outcome.state(), RuntimeState::Paused);
    assert!(outcome.frame().unwrap().status.simulation_paused);
    assert!(
        runtime
            .world()
            .resource::<Stages>()
            .0
            .ends_with(PAUSED_STAGES)
    );
    assert_eq!(
        runtime.control_status(ticket),
        Some(RuntimeControlStatus::Applied)
    );
}

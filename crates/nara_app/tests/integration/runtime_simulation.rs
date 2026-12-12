use std::time::Duration;

use nara_app::{
    App, CoreStage, FixedTime, RuntimeControl, RuntimeControlRequestResult, RuntimeControlStatus,
    RuntimeInstance, RuntimeState, RuntimeTimeSettings, StartupStage,
};
use nara_ecs::{ResMut, Resource};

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

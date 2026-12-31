use super::*;
use crate::prelude::FixedUpdate;
use nara_ecs::{IntoScheduleConfigs, ResMut};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Mode {
    MainMenu,
    InGame,
    Training,
}
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Pause {
    Playing,
    Paused,
}
impl SubStates for Pause {
    type SourceStates = State<Mode>;
    fn should_exist(mode: Mode) -> Option<Self> {
        (mode != Mode::MainMenu).then_some(Self::Playing)
    }
}
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Running(bool);
impl ComputedStates for Running {
    type SourceStates = (Mode, Pause);
    fn compute((mode, pause): (Mode, Pause)) -> Option<Self> {
        Some(Self(mode != Mode::MainMenu && pause == Pause::Playing))
    }
}
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Simulate;
impl ComputedStates for Simulate {
    type SourceStates = State<Running>;
    fn compute(running: Running) -> Option<Self> {
        running.0.then_some(Self)
    }
}
#[derive(Resource, Default)]
struct Log(Vec<&'static str>);
fn setup(fixed: bool) -> App {
    let mut app = App::new();
    if fixed {
        app.insert_fixed_state(Mode::InGame).unwrap();
    } else {
        app.insert_state(Mode::MainMenu).unwrap();
    }
    app.add_sub_state::<Pause>()
        .unwrap()
        .add_computed_state::<Running>()
        .unwrap()
        .add_computed_state::<Simulate>()
        .unwrap();
    app.init_resource::<Log>().unwrap();
    app.add_systems(OnEnter(Pause::Playing), |mut log: ResMut<Log>| {
        log.0.push("play")
    })
    .unwrap();
    app.add_systems(
        OnExit(Pause::Paused),
        |state: Res<State<Pause>>, mut log: ResMut<Log>| {
            assert_eq!(state.get(), &Pause::Paused);
            log.0.push("resume or leave");
        },
    )
    .unwrap();
    for (value, enter, exit) in [(true, "running", "stop"), (false, "paused", "leave pause")] {
        app.add_systems(OnEnter(Running(value)), move |mut log: ResMut<Log>| {
            log.0.push(enter)
        })
        .unwrap();
        app.add_systems(OnExit(Running(value)), move |mut log: ResMut<Log>| {
            log.0.push(exit)
        })
        .unwrap();
    }
    app.add_systems(OnEnter(Simulate), |mut log: ResMut<Log>| {
        log.0.push("simulate")
    })
    .unwrap();
    app.add_systems(OnExit(Simulate), |mut log: ResMut<Log>| log.0.push("halt"))
        .unwrap();
    app.add_systems(
        FixedUpdate,
        (|mut log: ResMut<Log>| log.0.push("tick")).run_if(in_state(Simulate)),
    )
    .unwrap();
    app
}
fn request<S: States>(app: &mut App, next: S) {
    app.world_mut()
        .unwrap()
        .resource_mut::<NextState<S>>()
        .set(next);
}
fn tick(app: &mut App) {
    app.step_fixed(Duration::from_millis(16)).unwrap();
}
#[test]
fn scoped_lifetime_and_tuple_computation_follow_registration_order() {
    let mut app = setup(false);
    tick(&mut app);
    assert!(!app.world().contains_resource::<State<Pause>>());
    request(&mut app, Mode::InGame);
    tick(&mut app);
    assert!(!app.world().contains_resource::<NextState<Running>>());
    request(&mut app, Pause::Paused);
    tick(&mut app);
    request(&mut app, Mode::Training);
    tick(&mut app);
    assert_eq!(app.world().resource::<State<Pause>>().get(), &Pause::Paused);
    request(&mut app, Mode::MainMenu);
    request(&mut app, Pause::Playing);
    tick(&mut app);
    assert!(!app.world().contains_resource::<State<Pause>>());
    assert!(!app.world().contains_resource::<NextState<Pause>>());
    assert!(!app.world().contains_resource::<State<Running>>());
    request(&mut app, Mode::InGame);
    tick(&mut app);
    assert_eq!(
        app.world().resource::<Log>().0,
        [
            "play",
            "running",
            "simulate",
            "tick",
            "stop",
            "paused",
            "halt",
            "resume or leave",
            "leave pause",
            "play",
            "running",
            "simulate",
            "tick"
        ]
    );
}
#[test]
fn fixed_sources_restore_absence_and_pending_requests() {
    let mut app = setup(true);
    tick(&mut app);
    request(&mut app, Pause::Paused);
    let snapshot = app.capture_fixed_timeline().unwrap();
    request(&mut app, Mode::MainMenu);
    tick(&mut app);
    assert!(!app.world().contains_resource::<State<Running>>());
    app.restore_fixed_timeline(&snapshot).unwrap();
    assert!(app.world().contains_resource::<State<Simulate>>());
    tick(&mut app);
    assert_eq!(
        app.world().resource::<State<Running>>().get(),
        &Running(false)
    );
    assert!(!app.world().contains_resource::<State<Simulate>>());
}
#[test]
fn derived_registration_rejects_missing_sources_and_conflicting_writers() {
    let mut app = App::new();
    assert!(app.add_sub_state::<Pause>().is_err());
    app.insert_state(Mode::MainMenu)
        .unwrap()
        .add_sub_state::<Pause>()
        .unwrap()
        .add_computed_state::<Running>()
        .unwrap();
    assert!(app.insert_state(Running(true)).is_err());
    assert!(app.add_sub_state::<Pause>().is_err());
}
#[test]
fn hooks_defer_requests_and_manual_computed_requests_are_ignored() {
    let mut app = setup(false);
    app.add_systems(
        OnEnter(Pause::Playing),
        |mut next: ResMut<NextState<Pause>>| next.set(Pause::Paused),
    )
    .unwrap();
    request(&mut app, Mode::InGame);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().contains_resource::<State<Simulate>>());
    app.world_mut()
        .unwrap()
        .insert_resource(NextState(Some(Running(true))));
    app.update_with_delta(Duration::ZERO).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<State<Running>>().get(),
        &Running(false)
    );
}

#[test]
fn mixed_cadences_are_rejected_before_installing_a_driver() {
    let mut app = App::new();
    app.insert_state(Mode::InGame)
        .unwrap()
        .insert_fixed_state(Pause::Playing)
        .unwrap();
    assert!(app.add_computed_state::<Running>().is_err());
    tick(&mut app);
    let snapshot = app.capture_fixed_timeline().unwrap();
    request(&mut app, Mode::Training);
    request(&mut app, Pause::Paused);
    tick(&mut app);
    app.restore_fixed_timeline(&snapshot).unwrap();
    assert_eq!(app.world().resource::<State<Mode>>().get(), &Mode::Training);
    assert_eq!(
        app.world().resource::<State<Pause>>().get(),
        &Pause::Playing
    );
    assert!(!app.world().contains_resource::<State<Running>>());
}

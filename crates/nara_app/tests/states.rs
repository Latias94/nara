use std::time::Duration;

use nara_app::{App, CoreStage, FrameIntent, NextState, OnEnter, OnExit, State, StateTransition};
use nara_ecs::{Res, ResMut, Resource};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Flow {
    #[default]
    Title,
    Playing,
    Finished,
}

#[derive(Default, Resource)]
struct Trace(Vec<(&'static str, Flow)>);

#[test]
fn lifecycle_hooks_run_once_and_publish_state_before_simulation() {
    let mut app = App::new();
    app.init_state::<Flow>()
        .unwrap()
        .init_state::<Flow>()
        .unwrap()
        .init_resource::<Trace>()
        .unwrap()
        .add_systems(OnEnter(Flow::Title), record("enter"))
        .unwrap()
        .add_systems(OnExit(Flow::Title), record("exit"))
        .unwrap()
        .add_systems(
            OnEnter(Flow::Playing),
            (record("enter"), |mut next: ResMut<NextState<Flow>>| {
                next.set(Flow::Finished)
            }),
        )
        .unwrap()
        .add_systems(OnExit(Flow::Playing), record("exit"))
        .unwrap()
        .add_systems(OnEnter(Flow::Finished), record("enter"))
        .unwrap()
        .add_systems(
            FrameIntent,
            |state: Res<State<Flow>>, mut next: ResMut<NextState<Flow>>| {
                if *state.get() == Flow::Title {
                    next.set(Flow::Playing);
                }
            },
        )
        .unwrap()
        .add_systems(StateTransition, record("transition"))
        .unwrap()
        .add_systems(CoreStage::FixedUpdate, record("tick"))
        .unwrap();

    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world().resource::<Trace>().0,
        [
            ("enter", Flow::Title),
            ("transition", Flow::Title),
            ("exit", Flow::Title),
            ("enter", Flow::Playing),
            ("tick", Flow::Playing),
        ]
    );
    app.step_fixed(Duration::from_millis(16)).unwrap();

    let world = app.world_mut().unwrap();
    assert_eq!(*world.resource::<State<Flow>>().get(), Flow::Finished);
    world.resource_mut::<NextState<Flow>>().set(Flow::Finished);
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(
        &app.world().resource::<Trace>().0[5..],
        [
            ("transition", Flow::Playing),
            ("exit", Flow::Playing),
            ("enter", Flow::Finished),
            ("tick", Flow::Finished),
            ("transition", Flow::Finished),
            ("tick", Flow::Finished),
        ]
    );
}

fn record(label: &'static str) -> impl Fn(Res<State<Flow>>, ResMut<Trace>) {
    move |state, mut trace| trace.0.push((label, *state.get()))
}

#[test]
fn a_variable_frame_applies_the_previous_updates_request_before_update() {
    let mut app = App::new();
    app.insert_state(Flow::Playing)
        .unwrap()
        .init_state::<Flow>()
        .unwrap()
        .init_resource::<Trace>()
        .unwrap()
        .add_systems(OnEnter(Flow::Playing), record("enter"))
        .unwrap()
        .add_systems(OnExit(Flow::Playing), record("exit"))
        .unwrap()
        .add_systems(OnEnter(Flow::Finished), record("enter"))
        .unwrap()
        .add_systems(
            CoreStage::Update,
            |state: Res<State<Flow>>,
             mut next: ResMut<NextState<Flow>>,
             mut trace: ResMut<Trace>| {
                trace.0.push(("update", *state.get()));
                next.set(Flow::Finished);
            },
        )
        .unwrap();

    app.update_with_delta(Duration::ZERO).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<Trace>().0,
        [
            ("enter", Flow::Playing),
            ("update", Flow::Playing),
            ("exit", Flow::Playing),
            ("enter", Flow::Finished),
            ("update", Flow::Finished),
        ]
    );
}

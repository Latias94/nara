use std::time::Duration;

use nara_app::{
    App, CoreStage, ExecutionProfile, FixedTime, FrameIntent, NextState, OnEnter, OnExit,
    PluginError, RuntimeTimeSettings, State, StateTransition,
};
use nara_ecs::{
    Res, ResMut, Resource, ScheduleLabel, World,
    bevy_ecs::{
        error::{BevyError, ErrorContext},
        schedule::{FixedBitSet, SystemExecutor, SystemSchedule},
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Flow {
    #[default]
    Title,
    Playing,
    Finished,
}

#[derive(Default, Resource)]
struct Trace(Vec<(&'static str, Flow)>);

struct UnexpectedExecutor;

impl SystemExecutor for UnexpectedExecutor {
    fn init(&mut self, _: &SystemSchedule) {}

    fn run(
        &mut self,
        _: &mut SystemSchedule,
        _: &mut World,
        _: Option<&FixedBitSet>,
        _: fn(BevyError, ErrorContext),
    ) {
        panic!("state hooks must use the selected execution profile");
    }

    fn set_apply_final_deferred(&mut self, _: bool) {}
}

#[test]
fn initialized_fixed_state_waits_for_a_fixed_tick() {
    let mut app = App::new();
    app.init_fixed_state::<Flow>()
        .unwrap()
        .init_fixed_state::<Flow>()
        .unwrap();
    assert_eq!(*app.world().resource::<State<Flow>>().get(), Flow::Title);
    app.world_mut()
        .unwrap()
        .resource_mut::<NextState<Flow>>()
        .set(Flow::Playing);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(*app.world().resource::<State<Flow>>().get(), Flow::Title);
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(*app.world().resource::<State<Flow>>().get(), Flow::Playing);
}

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
    app.set_execution_profile(ExecutionProfile::Serial).unwrap();
    for label in [
        OnEnter(Flow::Title).intern(),
        OnExit(Flow::Title).intern(),
        OnEnter(Flow::Playing).intern(),
    ] {
        app.get_schedule_mut(label)
            .unwrap()
            .unwrap()
            .set_executor(UnexpectedExecutor);
    }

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

#[test]
fn a_paused_frame_keeps_pending_state_until_an_exact_step_or_resume() {
    let mut app = App::new();
    app.insert_resource(RuntimeTimeSettings::default().with_paused(true))
        .unwrap()
        .init_state::<Flow>()
        .unwrap()
        .init_resource::<Trace>()
        .unwrap()
        .add_systems(OnEnter(Flow::Title), record("enter"))
        .unwrap()
        .add_systems(OnExit(Flow::Title), record("exit"))
        .unwrap()
        .add_systems(OnEnter(Flow::Playing), record("enter"))
        .unwrap()
        .add_systems(StateTransition, record("transition"))
        .unwrap()
        .add_systems(CoreStage::FixedUpdate, record("tick"))
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<NextState<Flow>>()
        .set(Flow::Playing);

    let step = Duration::from_millis(16);
    let paused = app.update_with_delta(step).unwrap();
    assert!(paused.status.simulation_paused);
    assert_eq!(app.world().resource::<Trace>().0, [("enter", Flow::Title)]);

    app.step_fixed(step).unwrap();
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

    let world = app.world_mut().unwrap();
    world.resource_mut::<NextState<Flow>>().set(Flow::Finished);
    app.update_with_delta(step).unwrap();
    assert_eq!(*app.world().resource::<State<Flow>>().get(), Flow::Playing);
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(false);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(*app.world().resource::<State<Flow>>().get(), Flow::Finished);
}

fn record(label: &'static str) -> impl Fn(Res<State<Flow>>, ResMut<Trace>) {
    move |state, mut trace| trace.0.push((label, *state.get()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Mode(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Overlay(bool);

#[test]
fn state_hooks_queue_changes_for_the_next_boundary_at_either_cadence() {
    for fixed in [false, true] {
        let mut app = App::new();
        if fixed {
            app.insert_fixed_state(Flow::Title).unwrap();
            app.insert_fixed_state(Mode(0)).unwrap();
            app.insert_fixed_state(Overlay(false)).unwrap();
        } else {
            app.insert_state(Flow::Title).unwrap();
            app.insert_state(Mode(0)).unwrap();
            app.insert_state(Overlay(false)).unwrap();
        }
        app.init_resource::<Trace>()
            .unwrap()
            .add_systems(OnExit(Flow::Title), |mut next: ResMut<NextState<Mode>>| {
                next.set(Mode(2))
            })
            .unwrap()
            .add_systems(
                OnEnter(Flow::Playing),
                |mut flow: ResMut<NextState<Flow>>, mut overlay: ResMut<NextState<Overlay>>| {
                    flow.set(Flow::Finished);
                    overlay.set(Overlay(true));
                },
            )
            .unwrap()
            .add_systems(OnEnter(Mode(1)), record("mode 1"))
            .unwrap()
            .add_systems(OnEnter(Mode(2)), record("mode 2"))
            .unwrap()
            .add_systems(OnEnter(Overlay(true)), record("overlay"))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.resource_mut::<NextState<Flow>>().set(Flow::Playing);
        world.resource_mut::<NextState<Mode>>().set(Mode(1));

        let step = Duration::from_millis(16);
        app.step_fixed(step).unwrap();
        assert_eq!(app.world().resource::<State<Mode>>().get(), &Mode(1));
        assert_eq!(
            app.world().resource::<State<Overlay>>().get(),
            &Overlay(false)
        );
        assert_eq!(
            app.world().resource::<Trace>().0,
            [("mode 1", Flow::Playing)]
        );

        app.step_fixed(step).unwrap();
        assert_eq!(app.world().resource::<State<Mode>>().get(), &Mode(2));
        assert_eq!(
            app.world().resource::<State<Overlay>>().get(),
            &Overlay(true)
        );
        assert_eq!(
            app.world().resource::<Trace>().0,
            [
                ("mode 1", Flow::Playing),
                ("mode 2", Flow::Finished),
                ("overlay", Flow::Finished),
            ]
        );
    }
}

#[test]
fn cross_cadence_registration_preserves_the_original_state_and_pending_change() {
    for fixed_first in [false, true] {
        let mut app = App::new();
        if fixed_first {
            app.insert_fixed_state(Flow::Title).unwrap();
        } else {
            app.insert_state(Flow::Title).unwrap();
        }
        app.world_mut()
            .unwrap()
            .resource_mut::<NextState<Flow>>()
            .set(Flow::Playing);
        app.init_state::<Flow>().unwrap();
        let result = if fixed_first {
            app.insert_state(Flow::Finished)
        } else {
            app.insert_fixed_state(Flow::Finished)
        };
        assert!(matches!(
            result,
            Err(PluginError::StateCadenceConflict { state })
                if state == std::any::type_name::<Flow>()
        ));
        assert_eq!(*app.world().resource::<State<Flow>>().get(), Flow::Title);
        app.update_with_delta(Duration::ZERO).unwrap();
        let after_frame = if fixed_first {
            Flow::Title
        } else {
            Flow::Playing
        };
        assert_eq!(*app.world().resource::<State<Flow>>().get(), after_frame);
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert_eq!(*app.world().resource::<State<Flow>>().get(), Flow::Playing);
    }
}

#[test]
fn same_cadence_registration_replaces_initial_state_and_clears_pending_change() {
    let step = Duration::from_millis(16);
    for insert in [App::insert_state::<Flow>, App::insert_fixed_state::<Flow>] {
        let mut app = App::new();
        insert(&mut app, Flow::Title).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<NextState<Flow>>()
            .set(Flow::Finished);
        insert(&mut app, Flow::Playing).unwrap();
        app.init_resource::<Trace>()
            .unwrap()
            .add_systems(OnEnter(Flow::Playing), record("enter"))
            .unwrap();

        app.step_fixed(step).unwrap();
        assert_eq!(*app.world().resource::<State<Flow>>().get(), Flow::Playing);
        assert_eq!(
            app.world().resource::<Trace>().0,
            [("enter", Flow::Playing)]
        );
    }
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

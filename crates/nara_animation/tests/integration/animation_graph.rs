use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4, PI},
    time::Duration,
};

use nara_app::App;
use nara_asset::{Assets, Handle, add_asset};
use nara_core::{EntityUuid, Quat, Vec2, Vec3};
use nara_ecs::{Entity, Messages, World};
use nara_reflect::Schema;

use nara_animation::graph::{
    AddLayerNode, AnimComparison, AnimCondition, AnimParam, AnimParameter, AnimationEvent,
    AnimationGraph, AnimationGraphError, AnimationGraphPlayer, AnimationNode, AnimationState,
    AnimationStateEvent, AnimationStateEventKind, Blend1DNode, Blend2DNode, BlendTimeSync,
    BoneMask, ClipNode, LayerMode, LayerWeight, RootMotion3d, RootMotionDelta, RootMotionMode,
    StateAlias, StateMachineNode, StateTransition, TransitionSource,
};
use nara_animation::{
    AnimationTargetEntities, KeyframeValue as Value, PropertyAnimationClip, PropertyAnimationError,
    PropertyAppliers, PropertyMarker,
    PropertyPlaybackMode::{Loop, Once},
    PropertyTrack, SimClock,
};
use nara_scene::spatial::{MorphWeights3d, Transform};

mod blend_spaces;
mod determinism;
#[path = "../support/animation_graph.rs"]
pub(crate) mod fixtures;
mod layers;
mod markers;
mod notify_windows;
mod reload;
mod reload_regressions;
mod root_motion;
mod source_loading;
mod state_machine;

use fixtures::*;

const EPSILON: f32 = 1e-5;

#[test]
fn graph_mixes_multiturn_scalar_angles_before_converting_to_quaternion() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let samples = [0.0, 6.0 * PI]
        .into_iter()
        .enumerate()
        .map(|(i, angle)| {
            (
                i as f32,
                once(
                    world,
                    100,
                    [track::<Transform>(
                        None,
                        "rotation_z",
                        [(0, Value::F32(angle))],
                    )],
                ),
            )
        })
        .collect();
    let root = AnimationNode::Blend1D(Blend1DNode {
        parameter: "blend".into(),
        samples,
        time_sync: BlendTimeSync::Independent,
    });
    let handle = graph(
        world,
        root,
        [AnimParameter::new("blend", AnimParam::Float(0.5))],
    );
    let entity = world
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(handle)))
        .id();
    app.step_fixed(ms(25)).unwrap();
    assert!(player(&app, entity).error().is_none());
    assert_rotation(pose(&app, entity).rotation, Quat::from_rotation_z(3.0 * PI));
}

fn machine<const N: usize>(
    states: [(&str, AnimationNode); N],
    transitions: Vec<StateTransition>,
) -> AnimationNode {
    AnimationNode::StateMachine(StateMachineNode {
        aliases: Vec::new(),
        initial: 0,
        states: states
            .into_iter()
            .map(|(name, node)| AnimationState::new(name, node))
            .collect(),
        transitions,
    })
}

fn transition(from: usize, to: usize) -> StateTransition {
    StateTransition {
        from: TransitionSource::State(from),
        to,
        conditions: vec![],
        exit_time: None,
        crossfade: Duration::ZERO,
    }
}

fn event_state(name: &str, node: AnimationNode) -> AnimationState {
    AnimationState {
        on_enter: vec![format!("{name}-enter")],
        on_exit: vec![format!("{name}-exit")],
        ..AnimationState::new(name, node)
    }
}

fn state_events(app: &mut App) -> Vec<AnimationStateEvent> {
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<AnimationStateEvent>>()
        .drain()
        .collect()
}

fn assert_state(app: &App, entity: Entity, state: &str, elapsed: u64) {
    let player = player(app, entity);
    assert!(player.error().is_none(), "{:?}", player.error());
    assert_eq!(player.current_state(), Some(state));
    assert_eq!(player.state_elapsed(), Some(ms(elapsed)));
}

fn weights(app: &App, entity: Entity) -> &[f32] {
    &app.world().get::<MorphWeights3d>(entity).unwrap().weights
}

fn assert_rotation(actual: Quat, expected: Quat) {
    assert!(actual.is_normalized());
    assert!(
        actual.abs_diff_eq(expected, EPSILON) || actual.abs_diff_eq(-expected, EPSILON),
        "expected rotation {expected:?}, got {actual:?}",
    );
}

fn messages(app: &App) -> &Messages<AnimationEvent> {
    app.world().resource::<Messages<AnimationEvent>>()
}

fn event(
    entity: Entity,
    clip: Handle<PropertyAnimationClip>,
    time: u64,
    name: &str,
) -> (
    Entity,
    Handle<PropertyAnimationClip>,
    Duration,
    String,
    SimClock,
) {
    (entity, clip, ms(time), name.into(), SimClock::Fixed)
}

fn marker_fields(
    event: &AnimationEvent,
) -> (
    Entity,
    Handle<PropertyAnimationClip>,
    Duration,
    String,
    SimClock,
) {
    (
        event.entity,
        event.clip,
        event.time,
        event.marker_name.clone(),
        event.clock,
    )
}

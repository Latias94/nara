use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4, PI},
    time::Duration,
};

use bevy_ecs::{entity::Entity, message::Messages, world::World};
use nara_app::App;
use nara_asset::{AssetPlugin, Handle, add_asset};
use nara_core::{EntityUuid, Quat, Vec2, Vec3};
use nara_reflect::{ComponentTypeId, Schema};

use super::{
    AddLayerNode, AnimComparison, AnimCondition, AnimParam, AnimParameter, AnimationEvent,
    AnimationGraph, AnimationGraphError, AnimationGraphPlayer, AnimationNode, AnimationState,
    Blend1DNode, Blend2DNode, BoneMask, ClipNode, LayerMode, LayerWeight, RootMotion3d,
    RootMotionDelta, StateMachineNode, StateTransition,
};
use crate::{
    animation::{
        AnimationClock, AnimationPlugin, AnimationTargetEntities, Easing, KeyframeValue as Value,
        PropertyAnimationClip, PropertyAppliers, PropertyKeyframe, PropertyMarker,
        PropertyPlaybackMode::{self, Loop, Once},
        PropertyTrack,
    },
    spatial::{MorphWeights3d, Transform3d},
};

const EPSILON: f32 = 1e-5;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin)).unwrap();
    app
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn track<C: Schema>(
    target: Option<EntityUuid>,
    path: &str,
    keys: impl IntoIterator<Item = (u64, Value)>,
) -> PropertyTrack {
    PropertyTrack::new(
        target,
        ComponentTypeId::new(C::COMPONENT_ID),
        path.parse().unwrap(),
        keys.into_iter()
            .map(|(time, value)| PropertyKeyframe::new(ms(time), value, Easing::Linear))
            .collect(),
    )
    .unwrap()
}

fn translation(
    target: Option<EntityUuid>,
    keys: impl IntoIterator<Item = (u64, Vec3)>,
) -> PropertyTrack {
    track::<Transform3d>(
        target,
        "translation",
        keys.into_iter()
            .map(|(time, value)| (time, Value::Vec3(value))),
    )
}

fn rotation(
    target: Option<EntityUuid>,
    keys: impl IntoIterator<Item = (u64, Quat)>,
) -> PropertyTrack {
    track::<Transform3d>(
        target,
        "rotation",
        keys.into_iter()
            .map(|(time, value)| (time, Value::Quat(value))),
    )
}

fn clip(
    length: u64,
    mode: PropertyPlaybackMode,
    tracks: impl IntoIterator<Item = PropertyTrack>,
    markers: &[(u64, &str)],
) -> PropertyAnimationClip {
    PropertyAnimationClip::new(
        ms(length),
        mode,
        tracks.into_iter().collect(),
        markers
            .iter()
            .map(|&(time, name)| PropertyMarker {
                time: ms(time),
                name: name.into(),
            })
            .collect(),
    )
    .unwrap()
}

fn once(
    world: &mut World,
    length: u64,
    tracks: impl IntoIterator<Item = PropertyTrack>,
) -> AnimationNode {
    let clip = clip(length, Once, tracks, &[]);
    ClipNode::new(add_asset(world, clip).unwrap()).into()
}

fn graph(
    world: &mut World,
    root: AnimationNode,
    parameters: impl IntoIterator<Item = AnimParameter>,
) -> Handle<AnimationGraph> {
    add_asset(world, AnimationGraph::new(root, parameters).unwrap()).unwrap()
}

fn machine<const N: usize>(
    states: [(&str, AnimationNode); N],
    transitions: Vec<StateTransition>,
) -> AnimationNode {
    AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: states
            .into_iter()
            .map(|(name, node)| AnimationState {
                name: name.into(),
                node,
            })
            .collect(),
        transitions,
    })
}

fn transition(from: usize, to: usize) -> StateTransition {
    StateTransition {
        from: Some(from),
        to,
        conditions: vec![],
        exit_time: None,
        crossfade: Duration::ZERO,
    }
}

fn player(app: &App, entity: Entity) -> &AnimationGraphPlayer {
    app.world().get::<AnimationGraphPlayer>(entity).unwrap()
}

fn set_parameter(app: &mut App, entity: Entity, name: &str, value: AnimParam) {
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .set_parameter(name, value)
        .unwrap();
}

fn assert_state(app: &App, entity: Entity, state: &str, elapsed: u64) {
    let player = player(app, entity);
    assert!(player.error().is_none(), "{:?}", player.error());
    assert_eq!(player.current_state(), Some(state));
    assert_eq!(player.state_elapsed(), Some(ms(elapsed)));
}

fn pose(app: &App, entity: Entity) -> Transform3d {
    *app.world().get::<Transform3d>(entity).unwrap()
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
) -> AnimationEvent {
    AnimationEvent {
        entity,
        clip,
        marker_name: name.into(),
        time: ms(time),
    }
}

#[test]
fn blend_1d_clamps_and_interpolates_over_uneven_samples_on_the_shortest_arc() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let samples = [
        (0.0, 0.0, Quat::IDENTITY),
        (2.0, 8.0, -Quat::from_rotation_y(2.0)),
        (6.0, 32.0, Quat::from_rotation_y(2.8)),
    ]
    .into_iter()
    .map(|(coordinate, x, orientation)| {
        let tracks = [
            translation(None, [(0, Vec3::X * x)]),
            rotation(None, [(0, orientation)]),
        ];
        (coordinate, once(world, 100, tracks))
    })
    .collect();
    let graph = graph(
        world,
        AnimationNode::Blend1D(Blend1DNode {
            parameter: "speed".into(),
            samples,
        }),
        [AnimParameter::new("speed", AnimParam::Float(0.0))],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    for (speed, x, angle) in [
        (-1.0, 0.0, 0.0),
        (1.0, 4.0, 1.0),
        (3.0, 14.0, 2.2),
        (8.0, 32.0, 2.8),
    ] {
        set_parameter(&mut app, entity, "speed", AnimParam::Float(speed));
        app.step_fixed(ms(10)).unwrap();
        assert!(player(&app, entity).error().is_none());
        let transform = pose(&app, entity);
        assert_eq!(transform.translation, Vec3::X * x, "speed {speed}");
        assert_rotation(transform.rotation, Quat::from_rotation_y(angle));
    }
}

#[test]
fn blend_2d_projects_to_the_hull_and_renormalizes_each_cooked_morph_field() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let mut node = |position, morph| {
        let clip = clip(100, Once, [translation(None, [(0, position)]), morph], &[]);
        let cooked = PropertyAnimationClip::from_cooked(&clip.encode_cooked().unwrap()).unwrap();
        AnimationNode::from(ClipNode::new(add_asset(world, cooked).unwrap()))
    };
    let origin = node(
        8.0 * Vec3::X,
        track::<MorphWeights3d>(None, "weights[1]", [(0, Value::F32(0.25))]),
    );
    let right = node(
        8.0 * Vec3::Y,
        track::<MorphWeights3d>(
            None,
            "weights[2]",
            [(0, Value::F32(0.0)), (100, Value::F32(1.0))],
        ),
    );
    let top = node(
        8.0 * Vec3::Z,
        track::<MorphWeights3d>(None, "weights[1]", [(0, Value::F32(1.0))]),
    );
    let graph = graph(
        world,
        AnimationNode::Blend2D(Blend2DNode {
            x_parameter: "x".into(),
            y_parameter: "y".into(),
            samples: vec![
                (Vec2::ZERO, origin),
                (2.0 * Vec2::X, right),
                (2.0 * Vec2::Y, top),
            ],
        }),
        [
            AnimParameter::new("x", AnimParam::Float(0.5)),
            AnimParameter::new("y", AnimParam::Float(0.5)),
        ],
    );
    let mut player = AnimationGraphPlayer::new(graph);
    player.clock = AnimationClock::Virtual;
    let entity = world
        .spawn((
            Transform3d::IDENTITY,
            MorphWeights3d {
                weights: vec![0.125, 0.125, -0.5],
            },
            player,
        ))
        .id();

    app.step_fixed(ms(50)).unwrap();
    assert_eq!(pose(&app, entity), Transform3d::IDENTITY);
    assert_eq!(weights(&app, entity), [0.125, 0.125, -0.5]);

    // Interior weights are (1/2, 1/4, 1/4). Only the origin and top author weights[1].
    app.update_with_delta(ms(50)).unwrap();
    assert_eq!(pose(&app, entity).translation, Vec3::new(4.0, 2.0, 2.0));
    assert_eq!(weights(&app, entity), [0.125, 0.5, 0.5]);

    // (1.5, 1.5) projects to (1, 1), halfway along the opposite edge.
    for name in ["x", "y"] {
        set_parameter(&mut app, entity, name, AnimParam::Float(1.5));
    }
    app.update_with_delta(ms(25)).unwrap();
    assert_eq!(pose(&app, entity).translation, Vec3::new(0.0, 4.0, 4.0));
    assert_eq!(weights(&app, entity), [0.125, 1.0, 0.75]);
}

#[test]
fn additive_layer_offsets_mapped_upper_body_from_the_authored_start_and_excludes_legs() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let chest_id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let legs_id = "00000000-0000-4000-8000-000000000002".parse().unwrap();
    let chest = world.spawn(Transform3d::IDENTITY).id();
    let legs = world.spawn(Transform3d::IDENTITY).id();
    let base_turn = Quat::from_rotation_y(0.4);
    let aim_start = Quat::from_rotation_y(-1.0);
    let base = once(
        world,
        100,
        [
            translation(Some(chest_id), [(0, 10.0 * Vec3::Y)]),
            rotation(Some(chest_id), [(0, base_turn)]),
            translation(Some(legs_id), [(0, Vec3::ZERO), (100, 8.0 * Vec3::Z)]),
        ],
    );
    let aim = once(
        world,
        100,
        [
            translation(Some(chest_id), [(0, 40.0 * Vec3::X), (100, 48.0 * Vec3::X)]),
            rotation(
                Some(chest_id),
                [
                    (0, aim_start),
                    (100, aim_start * Quat::from_rotation_x(1.2)),
                ],
            ),
            translation(Some(legs_id), [(0, 64.0 * Vec3::Z), (100, 104.0 * Vec3::Z)]),
        ],
    );
    let graph = graph(
        world,
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(aim),
            mask: Some(BoneMask::new([chest_id])),
            mode: LayerMode::Additive,
            weight: LayerWeight::Constant(0.5),
        }),
        [],
    );
    let owner = world
        .spawn((
            AnimationTargetEntities::new([(chest_id, chest), (legs_id, legs)].into()),
            AnimationGraphPlayer::new(graph),
        ))
        .id();

    for (offset, angle, stride) in [(2.0, 0.3, 4.0), (4.0, 0.6, 8.0)] {
        app.step_fixed(ms(50)).unwrap();
        assert!(player(&app, owner).error().is_none());
        let upper = pose(&app, chest);
        assert_eq!(upper.translation, Vec3::new(offset, 10.0, 0.0));
        assert_rotation(upper.rotation, base_turn * Quat::from_rotation_x(angle));
        assert_eq!(pose(&app, legs).translation, stride * Vec3::Z);
    }
}

#[test]
fn override_layers_use_parameter_weights_and_replace_the_final_pose() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let base = once(
        world,
        100,
        [translation(None, [(0, Vec3::ZERO), (100, 10.0 * Vec3::X)])],
    );
    let overlay = once(
        world,
        100,
        [translation(None, [(0, Vec3::ZERO), (100, 20.0 * Vec3::X)])],
    );
    let graph = graph(
        world,
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(overlay),
            mask: None,
            mode: LayerMode::Override,
            weight: LayerWeight::Parameter("override".into()),
        }),
        [AnimParameter::new("override", AnimParam::Float(0.25))],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    app.step_fixed(ms(50)).unwrap();
    assert_eq!(pose(&app, entity).translation, 6.25 * Vec3::X);

    set_parameter(&mut app, entity, "override", AnimParam::Float(2.0));
    app.step_fixed(ms(50)).unwrap();
    assert_eq!(pose(&app, entity).translation, 20.0 * Vec3::X);
}

#[test]
fn graph_refuses_an_immediate_writer_before_invoking_it() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PropertyAppliers>()
        .register("test.Immediate", |_, _, _, _| {
            panic!("graph called a nontransactional writer")
        });
    let immediate = PropertyTrack::new(
        None,
        ComponentTypeId::new("test.Immediate"),
        "value".parse().unwrap(),
        vec![PropertyKeyframe::new(
            Duration::ZERO,
            Value::F32(1.0),
            Easing::Linear,
        )],
    )
    .unwrap();
    let clip = once(world, 100, [translation(None, [(0, Vec3::X)]), immediate]);
    let graph = graph(world, clip, []);
    let owner = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    app.step_fixed(ms(10)).unwrap();
    assert!(
        matches!(player(&app, owner).error(), Some(AnimationGraphError::CustomPropertyWriter(id)) if id.as_str() == "test.Immediate")
    );
    assert_eq!(pose(&app, owner), Transform3d::IDENTITY);
}

#[test]
fn state_machine_uses_earliest_exit_then_declaration_order_and_advances_the_fade_remainder() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let idle = once(world, 160, [translation(None, [(0, Vec3::ZERO)])]);
    let walk = once(
        world,
        200,
        [translation(
            None,
            [(0, 100.0 * Vec3::X), (200, 300.0 * Vec3::X)],
        )],
    );
    let root = machine(
        [
            ("idle", idle.clone()),
            ("late", idle.clone()),
            ("walk", walk),
            ("tie", idle),
        ],
        vec![
            StateTransition {
                exit_time: Some(0.75),
                ..transition(0, 1)
            },
            StateTransition {
                exit_time: Some(0.5),
                crossfade: ms(100),
                ..transition(0, 2)
            },
            StateTransition {
                exit_time: Some(0.5),
                ..transition(0, 3)
            },
        ],
    );
    let graph = graph(world, root, []);
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    app.step_fixed(ms(60)).unwrap();
    assert_state(&app, entity, "idle", 60);
    assert_eq!(pose(&app, entity).translation, Vec3::ZERO);

    // Both exit times fall inside this step. The first half-length rule starts at 80 ms.
    app.step_fixed(ms(70)).unwrap();
    assert_state(&app, entity, "walk", 50);
    assert_eq!(pose(&app, entity).translation, 75.0 * Vec3::X);

    app.step_fixed(ms(50)).unwrap();
    assert_state(&app, entity, "walk", 100);
    assert_eq!(pose(&app, entity).translation, 200.0 * Vec3::X);
}

#[test]
fn a_tick_crosses_successive_timed_exits_and_keeps_the_final_state_age() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let intro = once(world, 100, []);
    let middle = once(world, 50, []);
    let end = once(
        world,
        100,
        [translation(None, [(0, Vec3::ZERO), (100, 100.0 * Vec3::X)])],
    );
    let graph = graph(
        world,
        machine(
            [("intro", intro), ("middle", middle), ("end", end)],
            vec![
                StateTransition {
                    exit_time: Some(0.5),
                    ..transition(0, 1)
                },
                StateTransition {
                    exit_time: Some(1.0),
                    ..transition(1, 2)
                },
            ],
        ),
        [],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    app.step_fixed(ms(125)).unwrap();
    assert_state(&app, entity, "end", 25);
    assert_eq!(pose(&app, entity).translation, 25.0 * Vec3::X);
}

#[test]
fn typed_conditions_keep_an_armed_trigger_until_a_transition_uses_it() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let empty = once(world, 100, []);
    let root = machine(
        [("grounded", empty.clone()), ("airborne", empty)],
        vec![
            StateTransition {
                conditions: vec![
                    AnimCondition::Bool {
                        parameter: "ready".into(),
                        value: true,
                    },
                    AnimCondition::Float {
                        parameter: "speed".into(),
                        comparison: AnimComparison::GreaterOrEqual,
                        value: 1.25,
                    },
                    AnimCondition::Int {
                        parameter: "gear".into(),
                        comparison: AnimComparison::Equal,
                        value: 2,
                    },
                    AnimCondition::Trigger {
                        parameter: "jump".into(),
                    },
                ],
                ..transition(0, 1)
            },
            transition(1, 0),
        ],
    );
    let graph = graph(
        world,
        root,
        [
            AnimParameter::new("ready", AnimParam::Bool(true)),
            AnimParameter::new("speed", AnimParam::Float(1.25)),
            AnimParameter::new("gear", AnimParam::Int(2)),
            AnimParameter::new("jump", AnimParam::Trigger),
        ],
    );
    let entity = world.spawn(AnimationGraphPlayer::new(graph)).id();

    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "grounded", 10);
    set_parameter(&mut app, entity, "jump", AnimParam::Trigger);
    for (elapsed, ready, speed, gear) in [
        (20, false, 1.25, 2),
        (30, true, 1.0, 2),
        (40, true, 1.25, 1),
    ] {
        set_parameter(&mut app, entity, "ready", AnimParam::Bool(ready));
        set_parameter(&mut app, entity, "speed", AnimParam::Float(speed));
        set_parameter(&mut app, entity, "gear", AnimParam::Int(gear));
        app.step_fixed(ms(10)).unwrap();
        assert_state(&app, entity, "grounded", elapsed);
    }

    set_parameter(&mut app, entity, "gear", AnimParam::Int(2));
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "airborne", 10);
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "grounded", 10);
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "grounded", 20);

    set_parameter(&mut app, entity, "jump", AnimParam::Trigger);
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "airborne", 10);
}

#[test]
fn loop_markers_keep_their_authored_times_and_fire_once_per_crossing() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_asset(
        world,
        clip(80, Loop, [], &[(0, "start"), (30, "step"), (80, "end")]),
    )
    .unwrap();
    let graph = graph(world, ClipNode::new(clip).into(), []);
    let entity = world.spawn(AnimationGraphPlayer::new(graph)).id();
    let mut cursor = messages(&app).get_cursor_current();

    for (delta, crossings) in [
        (30, &[(0, "start"), (30, "step")][..]),
        (50, &[(80, "end"), (0, "start")]),
        (1, &[]),
        (
            159,
            &[
                (30, "step"),
                (80, "end"),
                (0, "start"),
                (30, "step"),
                (80, "end"),
                (0, "start"),
            ],
        ),
        (1, &[]),
    ] {
        app.step_fixed(ms(delta)).unwrap();
        let expected = crossings
            .iter()
            .map(|&(time, name)| event(entity, clip, time, name))
            .collect::<Vec<_>>();
        assert_eq!(
            cursor.read(messages(&app)).cloned().collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn crossfade_markers_use_the_weight_at_each_crossing_and_skip_zero_weight() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let outgoing = add_asset(
        world,
        clip(160, Once, [], &[(30, "source-early"), (80, "source-late")]),
    )
    .unwrap();
    let incoming = add_asset(
        world,
        clip(
            160,
            Once,
            [],
            &[
                (0, "entry"),
                (20, "dest-early"),
                (40, "dest-half"),
                (70, "dest-late"),
            ],
        ),
    )
    .unwrap();
    let root = machine(
        [
            ("source", ClipNode::new(outgoing).into()),
            ("destination", ClipNode::new(incoming).into()),
        ],
        vec![StateTransition {
            conditions: vec![AnimCondition::Trigger {
                parameter: "switch".into(),
            }],
            crossfade: ms(80),
            ..transition(0, 1)
        }],
    );
    let graph = graph(
        world,
        root,
        [AnimParameter::new("switch", AnimParam::Trigger)],
    );
    let default = world.spawn(AnimationGraphPlayer::new(graph)).id();
    let mut player = AnimationGraphPlayer::new(graph);
    player.set_marker_threshold(0.0).unwrap();
    let any_positive = world.spawn(player).id();
    let mut cursor = messages(&app).get_cursor_current();

    app.step_fixed(ms(20)).unwrap();
    assert_eq!(cursor.read(messages(&app)).count(), 0);
    for entity in [default, any_positive] {
        set_parameter(&mut app, entity, "switch", AnimParam::Trigger);
    }
    app.step_fixed(ms(80)).unwrap();

    let (default_events, any_positive_events): (Vec<_>, Vec<_>) = cursor
        .read(messages(&app))
        .cloned()
        .partition(|event| event.entity == default);
    assert_eq!(
        default_events,
        [
            event(default, outgoing, 30, "source-early"),
            event(default, incoming, 40, "dest-half"),
            event(default, incoming, 70, "dest-late"),
        ]
    );
    assert_eq!(
        any_positive_events,
        [
            event(any_positive, outgoing, 30, "source-early"),
            event(any_positive, incoming, 20, "dest-early"),
            event(any_positive, incoming, 40, "dest-half"),
            event(any_positive, outgoing, 80, "source-late"),
            event(any_positive, incoming, 70, "dest-late"),
        ]
    );
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(cursor.read(messages(&app)).count(), 0);
}

#[test]
fn designated_root_extracts_looped_translation_and_rotation_while_scale_animates() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let root_id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let locked_pose = Transform3d {
        translation: Vec3::splat(20.0),
        rotation: Quat::from_rotation_z(0.4),
        ..Transform3d::IDENTITY
    };
    let root = world.spawn(locked_pose).id();
    let start = Vec3::new(3.0, 1.0, -5.0);
    let tracks = [
        translation(Some(root_id), [(0, start), (100, start + 2.0 * Vec3::Z)]),
        rotation(
            Some(root_id),
            [(0, Quat::IDENTITY), (100, Quat::from_rotation_y(FRAC_PI_2))],
        ),
        track::<Transform3d>(Some(root_id), "scale", [(0, Value::Vec3(Vec3::splat(1.5)))]),
        translation(None, [(0, Vec3::Y)]),
    ];
    let clip = add_asset(world, clip(100, Loop, tracks, &[])).unwrap();
    let graph = graph(world, ClipNode::new(clip).into(), []);
    let owner = world
        .spawn((
            Transform3d::IDENTITY,
            AnimationTargetEntities::new([(root_id, root)].into()),
            AnimationGraphPlayer::new(graph),
            RootMotion3d::new(Some(root_id)),
        ))
        .id();

    let mut travelled = RootMotionDelta::IDENTITY;
    for (step, position, heading) in [
        (50, Vec3::Z, FRAC_PI_4),
        (150, Vec3::new(2.0, 0.0, 2.0), PI),
        (25, Vec3::new(2.0, 0.0, 1.5), PI + FRAC_PI_4 / 2.0),
    ] {
        app.step_fixed(ms(step)).unwrap();
        assert!(player(&app, owner).error().is_none());
        travelled = travelled.then(app.world().get::<RootMotion3d>(owner).unwrap().delta());
        assert!(
            travelled.translation.abs_diff_eq(position, EPSILON),
            "expected {position:?}, got {travelled:?}"
        );
        assert_rotation(travelled.rotation, Quat::from_rotation_y(heading));
        assert_eq!(
            pose(&app, root),
            Transform3d {
                scale: Vec3::splat(1.5),
                ..locked_pose
            }
        );
        assert_eq!(pose(&app, owner).translation, Vec3::Y);
    }
}

#[test]
fn root_motion_crossfade_blends_simultaneous_turning_displacement_in_one_frame() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let make_clip = |world: &mut World| {
        add_asset(
            world,
            clip(
                100,
                Loop,
                [
                    translation(None, [(0, Vec3::ZERO), (100, Vec3::X)]),
                    rotation(
                        None,
                        [(0, Quat::IDENTITY), (100, Quat::from_rotation_y(FRAC_PI_2))],
                    ),
                ],
                &[],
            ),
        )
        .unwrap()
    };
    let first = make_clip(world);
    let second = make_clip(world);
    let graph = graph(
        world,
        machine(
            [
                ("first", ClipNode::new(first).with_mode(Loop).into()),
                ("second", ClipNode::new(second).with_mode(Loop).into()),
            ],
            vec![StateTransition {
                crossfade: ms(100),
                ..transition(0, 1)
            }],
        ),
        [],
    );
    let owner = world
        .spawn((
            Transform3d::IDENTITY,
            AnimationGraphPlayer::new(graph),
            RootMotion3d::new(None),
        ))
        .id();

    app.step_fixed(ms(50)).unwrap();
    let half = RootMotionDelta {
        translation: 0.5 * Vec3::X,
        rotation: Quat::from_rotation_y(FRAC_PI_4),
    };
    let first_tick = app.world().get::<RootMotion3d>(owner).unwrap().delta();
    assert!(
        first_tick
            .translation
            .abs_diff_eq(half.translation, EPSILON)
    );
    assert_rotation(first_tick.rotation, half.rotation);

    app.step_fixed(ms(50)).unwrap();
    let second_tick = app.world().get::<RootMotion3d>(owner).unwrap().delta();
    let total = first_tick.then(second_tick);
    assert!(
        total.translation.abs_diff_eq(Vec3::X, EPSILON),
        "first {first_tick:?}, second {second_tick:?}, total {total:?}"
    );
    assert_rotation(total.rotation, Quat::from_rotation_y(FRAC_PI_2));
}

#[test]
fn root_motion_crossfade_applies_the_destination_for_the_rest_of_the_tick() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let idle = once(world, 200, []);
    let walk = once(
        world,
        200,
        [translation(None, [(0, Vec3::ZERO), (200, 2.0 * Vec3::X)])],
    );
    let graph = graph(
        world,
        machine(
            [("idle", idle), ("walk", walk)],
            vec![StateTransition {
                crossfade: ms(100),
                ..transition(0, 1)
            }],
        ),
        [],
    );
    let owner = world
        .spawn((
            Transform3d::IDENTITY,
            AnimationGraphPlayer::new(graph),
            RootMotion3d::default(),
        ))
        .id();

    app.step_fixed(ms(150)).unwrap();
    assert_state(&app, owner, "walk", 150);
    // The shared first 100 ms contributes half of one unit. The next 50 ms contributes
    // half a unit at full influence.
    let motion = app.world().get::<RootMotion3d>(owner).unwrap().delta();
    assert!(motion.translation.abs_diff_eq(Vec3::X, EPSILON));
    assert_eq!(pose(&app, owner), Transform3d::IDENTITY);
}

#[test]
fn incompatible_morph_target_withholds_pose_clock_markers_and_trigger_until_repaired() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let ready = once(world, 100, []);
    let deform = add_asset(
        world,
        clip(
            100,
            Once,
            [
                track::<MorphWeights3d>(None, "weights[0]", [(0, Value::F32(0.75))]),
                track::<MorphWeights3d>(None, "weights[1]", [(0, Value::F32(0.5))]),
            ],
            &[(5, "deform")],
        ),
    )
    .unwrap();
    let root = machine(
        [("ready", ready), ("deform", ClipNode::new(deform).into())],
        vec![StateTransition {
            conditions: vec![AnimCondition::Trigger {
                parameter: "deform".into(),
            }],
            ..transition(0, 1)
        }],
    );
    let graph = graph(
        world,
        root,
        [AnimParameter::new("deform", AnimParam::Trigger)],
    );
    let entity = world
        .spawn((
            MorphWeights3d {
                weights: vec![0.25],
            },
            AnimationGraphPlayer::new(graph),
        ))
        .id();
    let mut cursor = messages(&app).get_cursor_current();

    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "ready", 10);
    set_parameter(&mut app, entity, "deform", AnimParam::Trigger);
    app.step_fixed(ms(10)).unwrap();
    let failed = player(&app, entity);
    assert!(
        matches!(failed.error(), Some(AnimationGraphError::Property(_))),
        "{:?}",
        failed.error()
    );
    assert_eq!(failed.current_state(), Some("ready"));
    assert_eq!(failed.state_elapsed(), Some(ms(10)));
    assert_eq!(weights(&app, entity), [0.25]);
    assert_eq!(cursor.read(messages(&app)).count(), 0);

    app.world_mut()
        .unwrap()
        .get_mut::<MorphWeights3d>(entity)
        .unwrap()
        .weights
        .push(-0.5);
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "deform", 10);
    assert_eq!(weights(&app, entity), [0.75, 0.5]);
    assert_eq!(
        cursor.read(messages(&app)).cloned().collect::<Vec<_>>(),
        [event(entity, deform, 5, "deform")]
    );
}

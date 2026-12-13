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
use nara_scene::spatial::{MorphWeights3d, Transform2d, Transform3d};

#[path = "../support/animation_graph.rs"]
mod fixtures;
#[path = "animation_graph/reload_regressions.rs"]
mod reload_regressions;

use fixtures::*;

const EPSILON: f32 = 1e-5;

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

#[test]
fn alias_cuts_timed_chains_and_self_transitions_emit_only_on_commit() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = once(world, 20, [translation(None, [(0, Vec3::X)])]);
    let graph = graph(
        world,
        AnimationNode::StateMachine(StateMachineNode {
            initial: 0,
            states: ["idle", "walk", "run"]
                .map(|name| event_state(name, clip.clone()))
                .into(),
            aliases: vec![StateAlias {
                name: "grounded".into(),
                states: vec![0, 1],
            }],
            transitions: vec![
                StateTransition {
                    from: TransitionSource::Alias(0),
                    conditions: vec![AnimCondition::Trigger {
                        parameter: "go".into(),
                    }],
                    ..transition(0, 1)
                },
                StateTransition {
                    from: TransitionSource::Any,
                    conditions: vec![AnimCondition::Trigger {
                        parameter: "go".into(),
                    }],
                    ..transition(0, 2)
                },
                StateTransition {
                    exit_time: Some(0.5),
                    ..transition(1, 2)
                },
                StateTransition {
                    conditions: vec![AnimCondition::Trigger {
                        parameter: "again".into(),
                    }],
                    ..transition(2, 2)
                },
            ],
        }),
        [
            AnimParameter::new("go", AnimParam::Trigger),
            AnimParameter::new("again", AnimParam::Trigger),
        ],
    );
    let mut graph_player = AnimationGraphPlayer::new(graph);
    graph_player
        .set_parameter("go", AnimParam::Trigger)
        .unwrap();
    let entity = world.spawn(graph_player).id();

    app.step_fixed(ms(20)).unwrap();
    assert!(state_events(&mut app).is_empty());
    assert_eq!(player(&app, entity).current_state(), None);
    assert_eq!(
        player(&app, entity).parameter("go"),
        Some(AnimParam::Trigger)
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(Transform3d::IDENTITY);
    app.step_fixed(ms(20)).unwrap();
    assert_state(&app, entity, "run", 10);
    let events = state_events(&mut app);
    use AnimationStateEventKind::{Enter, Exit};
    assert!(events.iter().all(|event| event.entity == entity));
    assert_eq!(
        events
            .iter()
            .map(|event| (event.state.as_str(), event.kind, event.name.as_str()))
            .collect::<Vec<_>>(),
        [
            ("idle", Enter, "idle-enter"),
            ("idle", Exit, "idle-exit"),
            ("walk", Enter, "walk-enter"),
            ("walk", Exit, "walk-exit"),
            ("run", Enter, "run-enter"),
        ]
    );
    set_parameter(&mut app, entity, "again", AnimParam::Trigger);
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(
        state_events(&mut app)
            .into_iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>(),
        [Exit, Enter]
    );
    app.step_fixed(ms(10)).unwrap();
    assert!(state_events(&mut app).is_empty());
}

#[test]
fn reload_dead_blends_the_committed_transform_and_morph_with_outgoing_velocity() {
    use nara_asset::Assets;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let morph = |value| track::<MorphWeights3d>(None, "weights[0]", [(0, Value::F32(value))]);
    let old_rotation = Quat::from_rotation_y(1.0);
    let new_rotation = Quat::from_rotation_y(2.0);
    let old = once(
        world,
        1000,
        [
            translation(None, [(0, 10.0 * Vec3::X), (1000, 110.0 * Vec3::X)]),
            rotation(None, [(0, old_rotation)]),
            morph(0.3),
        ],
    );
    let new = once(
        world,
        1000,
        [
            translation(None, [(0, 30.0 * Vec3::X)]),
            rotation(None, [(0, new_rotation)]),
            morph(0.7),
        ],
    );
    let handle = graph(
        world,
        machine([("moving", old)], vec![]),
        [
            AnimParameter::new("retained", AnimParam::Float(0.0)),
            AnimParameter::new("retagged", AnimParam::Float(0.0)),
            AnimParameter::new("removed", AnimParam::Bool(false)),
        ],
    );
    let replacement = AnimationGraph::new(
        AnimationNode::StateMachine(StateMachineNode {
            initial: 0,
            states: vec![
                event_state("sleeping", new.clone()),
                event_state("moving", new),
            ],
            aliases: vec![],
            transitions: vec![],
        }),
        [
            AnimParameter::new("retained", AnimParam::Float(0.0)),
            AnimParameter::new("retagged", AnimParam::Int(7)),
        ],
    )
    .unwrap();
    let mut graph_player = AnimationGraphPlayer::new(handle);
    graph_player.set_hot_reload_blend_duration(ms(100));
    graph_player
        .set_parameter("retained", AnimParam::Float(1.0))
        .unwrap();
    graph_player
        .set_parameter("retagged", AnimParam::Float(2.0))
        .unwrap();
    graph_player
        .set_parameter("removed", AnimParam::Bool(true))
        .unwrap();
    let entity = world
        .spawn((
            Transform3d::IDENTITY,
            MorphWeights3d { weights: vec![0.0] },
            graph_player,
        ))
        .id();
    app.step_fixed(ms(10)).unwrap();
    app.step_fixed(ms(10)).unwrap();
    let outgoing = pose(&app, entity);
    assert!((outgoing.translation.x - 12.0).abs() < EPSILON);

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<AnimationGraph>>()
        .insert(handle, replacement);
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation, outgoing.translation);
    assert_rotation(pose(&app, entity).rotation, old_rotation);
    assert_eq!(weights(&app, entity), &[0.3]);
    assert_state(&app, entity, "moving", 10);
    assert_eq!(
        player(&app, entity).parameter("retained"),
        Some(AnimParam::Float(1.0))
    );
    assert_eq!(
        player(&app, entity).parameter("retagged"),
        Some(AnimParam::Int(7))
    );
    assert_eq!(player(&app, entity).parameter("removed"), None);
    assert!(state_events(&mut app).is_empty());

    app.step_fixed(ms(50)).unwrap();
    // Halfway, the old 100 units/s contributes 5 units before the offset's 0.5 decay.
    assert!((pose(&app, entity).translation.x - 23.5).abs() < EPSILON);
    assert_rotation(pose(&app, entity).rotation, Quat::from_rotation_y(1.5));
    assert!((weights(&app, entity)[0] - 0.5).abs() < EPSILON);
    app.step_fixed(ms(50)).unwrap();
    assert_eq!(pose(&app, entity).translation.x, 30.0);
    assert_rotation(pose(&app, entity).rotation, new_rotation);
    assert_eq!(weights(&app, entity), &[0.7]);
}

#[test]
fn reload_preserves_velocity_across_vector_and_axis_tracks_as_a_state_stops_writing() {
    use nara_asset::Assets;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let old = once(
        world,
        1000,
        [translation(
            None,
            [
                (0, Vec3::new(10.0, 20.0, 0.0)),
                (1000, Vec3::new(110.0, 120.0, 0.0)),
            ],
        )],
    );
    let arm = once(
        world,
        1000,
        [track::<Transform3d>(
            None,
            "translation.x",
            [(0, Value::F32(30.0))],
        )],
    );
    let still = once(world, 1000, []);
    let replacement = AnimationGraph::new(
        machine(
            [("arm", arm), ("still", still)],
            vec![StateTransition {
                exit_time: Some(0.025),
                ..transition(0, 1)
            }],
        ),
        [],
    )
    .unwrap();
    let handle = graph(world, old, []);
    let mut graph_player = AnimationGraphPlayer::new(handle);
    graph_player.set_hot_reload_blend_duration(ms(100));
    let entity = world.spawn((Transform3d::IDENTITY, graph_player)).id();
    app.step_fixed(ms(10)).unwrap();
    app.step_fixed(ms(10)).unwrap();
    let outgoing = pose(&app, entity).translation;

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<AnimationGraph>>()
        .insert(handle, replacement);
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation, outgoing);
    app.step_fixed(ms(50)).unwrap();
    assert_eq!(player(&app, entity).current_state(), Some("still"));
    let halfway = pose(&app, entity).translation;
    // X finishes at the last sample of the new state. Y returns to its rest pose.
    assert!((halfway.x - 23.5).abs() < EPSILON);
    assert!((halfway.y - 13.5).abs() < EPSILON);
    app.step_fixed(ms(50)).unwrap();
    assert_eq!(pose(&app, entity).translation, 30.0 * Vec3::X);
}

#[test]
fn rejecting_a_revision_keeps_the_old_playback_and_discards_candidate_state_events() {
    use nara_asset::Assets;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let old = once(
        world,
        1000,
        [translation(None, [(0, Vec3::X), (1000, 101.0 * Vec3::X)])],
    );
    let invalid = once(
        world,
        1000,
        [track::<Transform3d>(
            None,
            "translation",
            [(0, Value::F32(1.0))],
        )],
    );
    let new = once(world, 1000, [translation(None, [(0, Vec3::X * 10.0)])]);
    let make_graph = |state| {
        AnimationNode::StateMachine(StateMachineNode {
            initial: 0,
            states: vec![state],
            aliases: vec![],
            transitions: vec![],
        })
    };
    let handle = graph(world, make_graph(event_state("old", old)), []);
    let bad = AnimationGraph::new(make_graph(event_state("invalid", invalid)), []).unwrap();
    let corrected = AnimationGraph::new(make_graph(event_state("new", new)), []).unwrap();
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(handle)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(state_events(&mut app)[0].name, "old-enter");
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<AnimationGraph>>()
        .insert(handle, bad);
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(player(&app, entity).current_state(), Some("old"));
    assert_eq!(player(&app, entity).state_elapsed(), Some(ms(20)));
    assert_eq!(pose(&app, entity).translation.x, 3.0);
    assert!(matches!(
        player(&app, entity).error(),
        Some(AnimationGraphError::Property(
            PropertyAnimationError::WrongValue(_)
        ))
    ));
    assert!(state_events(&mut app).is_empty());

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<AnimationGraph>>()
        .insert(handle, corrected);
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "new", 10);
    assert_eq!(pose(&app, entity).translation.x, 3.0);
    assert_eq!(
        state_events(&mut app)
            .into_iter()
            .map(|event| event.name)
            .collect::<Vec<_>>(),
        ["old-exit", "new-enter"]
    );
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

#[test]
fn overlay_markers_follow_layer_activations_without_editing_the_cooked_clip() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let baked = clip(40, Once, [], &[(7, "baked"), (20, "ending")]);
    let bytes = baked.encode_cooked().unwrap();
    let handle = add_asset(world, PropertyAnimationClip::from_cooked(&bytes).unwrap()).unwrap();
    let layered = graph(
        world,
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(ClipNode::new(handle).into()),
            layer: Box::new(ClipNode::new(handle).into()),
            mask: None,
            mode: LayerMode::Additive,
            weight: LayerWeight::Constant(1.0),
        }),
        [],
    );
    let plain = graph(world, ClipNode::new(handle).into(), []);
    let mut fixed = AnimationGraphPlayer::new(layered);
    fixed
        .set_marker_overlay(
            handle,
            [(9, "overlay-end"), (7, "baked"), (4, "overlay-start")]
                .map(|(time, name)| PropertyMarker {
                    time: ms(time),
                    name: name.into(),
                })
                .into(),
        )
        .unwrap();
    let layered_owner = world.spawn(fixed).id();
    let mut real = AnimationGraphPlayer::new(plain);
    real.clock = SimClock::Real;
    let plain_owner = world.spawn(real).id();
    let mut cursor = messages(&app).get_cursor_current();

    app.step_fixed(ms(10)).unwrap();
    let first: Vec<_> = player(&app, layered_owner).clip_play_ids(handle).collect();
    assert_eq!(first.len(), 2);
    assert_ne!(first[0], first[1]);
    let emitted: Vec<_> = cursor.read(messages(&app)).collect();
    let expected: Vec<_> = [(4, "overlay-start"), (7, "baked"), (9, "overlay-end")]
        .into_iter()
        .flat_map(|(time, name)| first.iter().map(move |&id| (ms(time), name, id)))
        .collect();
    assert!(emitted.iter().all(|event| event.entity == layered_owner
        && event.clip == handle
        && event.clock == SimClock::Fixed));
    assert_eq!(
        emitted
            .iter()
            .map(|event| (event.time, event.marker_name.as_str(), event.play_id))
            .collect::<Vec<_>>(),
        expected
    );

    app.update_with_delta(ms(10)).unwrap();
    let plain_play = player(&app, plain_owner)
        .clip_play_ids(handle)
        .next()
        .unwrap();
    assert_eq!(
        cursor.read(messages(&app)).cloned().collect::<Vec<_>>(),
        [AnimationEvent {
            entity: plain_owner,
            clip: handle,
            clock: SimClock::Real,
            play_id: plain_play,
            marker_name: "baked".into(),
            time: ms(7),
        }]
    );
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(layered_owner)
        .unwrap()
        .restart();
    app.step_fixed(ms(10)).unwrap();
    let restarted: Vec<_> = player(&app, layered_owner).clip_play_ids(handle).collect();
    assert_eq!(restarted.len(), 2);
    assert!(
        restarted
            .iter()
            .all(|id| !first.contains(id) && *id != plain_play)
    );
    let emitted: Vec<_> = cursor.read(messages(&app)).collect();
    assert_eq!(emitted.len(), 6);
    assert_eq!(
        emitted
            .iter()
            .filter(|event| event.marker_name == "overlay-start")
            .map(|event| event.play_id)
            .collect::<Vec<_>>(),
        restarted
    );
    let resident = app
        .world()
        .resource::<Assets<PropertyAnimationClip>>()
        .get(handle)
        .unwrap();
    assert_eq!(resident, &baked);
    assert_eq!(resident.encode_cooked().unwrap(), bytes);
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
            time_sync: BlendTimeSync::Independent,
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
            time_sync: BlendTimeSync::Independent,
        }),
        [
            AnimParameter::new("x", AnimParam::Float(0.5)),
            AnimParameter::new("y", AnimParam::Float(0.5)),
        ],
    );
    let mut player = AnimationGraphPlayer::new(graph);
    player.clock = SimClock::Virtual;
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
fn blend_spaces_align_reactivated_clips_and_use_the_weighted_cycle() {
    for two_dimensional in [false, true] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let mut make_clip = |length, markers: &[(u64, &str)]| {
            let clip = clip(
                length,
                Loop,
                [translation(None, [(0, Vec3::ZERO), (length, Vec3::X)])],
                markers,
            );
            ClipNode::new(add_asset(world, clip).unwrap()).into()
        };
        let walk = make_clip(1000, &[]);
        let run = make_clip(600, &[(100, "past"), (300, "aligned")]);
        let root = if two_dimensional {
            AnimationNode::Blend2D(Blend2DNode {
                x_parameter: "speed".into(),
                y_parameter: "strafe".into(),
                samples: vec![(Vec2::ZERO, walk), (Vec2::X, run)],
                time_sync: BlendTimeSync::Phase,
            })
        } else {
            AnimationNode::Blend1D(Blend1DNode {
                parameter: "speed".into(),
                samples: vec![(0.0, walk), (1.0, run)],
                time_sync: BlendTimeSync::Phase,
            })
        };
        let graph = graph(
            world,
            root,
            [
                AnimParameter::new("speed", AnimParam::Float(0.0)),
                AnimParameter::new("strafe", AnimParam::Float(0.0)),
            ],
        );
        let entity = world
            .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
            .id();
        let mut cursor = messages(&app).get_cursor_current();

        for (speed, step, phase) in [
            (0.0, 250, 0.25),
            (0.5, 200, 0.5),
            (1.0, 150, 0.75),
            (0.0, 125, 0.875),
        ] {
            set_parameter(&mut app, entity, "speed", AnimParam::Float(speed));
            app.step_fixed(ms(step)).unwrap();
            assert!(player(&app, entity).error().is_none());
            assert!(
                pose(&app, entity)
                    .translation
                    .abs_diff_eq(Vec3::X * phase, EPSILON)
            );
            let names: Vec<_> = cursor
                .read(messages(&app))
                .map(|event| event.marker_name.as_str())
                .collect();
            assert_eq!(names, if speed == 0.5 { &["aligned"][..] } else { &[] });
        }
    }
}

#[test]
fn a_phase_synchronized_exit_uses_the_cycles_already_played() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let slow = add_asset(world, clip(1000, Loop, [], &[])).unwrap();
    let fast = add_asset(world, clip(250, Loop, [], &[(250, "cycle-end")])).unwrap();
    let blend = AnimationNode::Blend1D(Blend1DNode {
        parameter: "rate".into(),
        samples: vec![
            (0.0, ClipNode::new(slow).into()),
            (1.0, ClipNode::new(fast).into()),
        ],
        time_sync: BlendTimeSync::Phase,
    });
    let done = once(world, 1000, []);
    let root = machine(
        [("locomotion", blend), ("done", done)],
        vec![StateTransition {
            exit_time: Some(1.0),
            ..transition(0, 1)
        }],
    );
    let graph = graph(
        world,
        root,
        [AnimParameter::new("rate", AnimParam::Float(0.0))],
    );
    let entity = world.spawn(AnimationGraphPlayer::new(graph)).id();
    let mut cursor = messages(&app).get_cursor_current();
    app.step_fixed(ms(500)).unwrap();
    assert_state(&app, entity, "locomotion", 500);

    set_parameter(&mut app, entity, "rate", AnimParam::Float(1.0));
    app.step_fixed(ms(200)).unwrap();
    assert_state(&app, entity, "done", 75);
    assert_eq!(
        cursor
            .read(messages(&app))
            .map(marker_fields)
            .collect::<Vec<_>>(),
        [event(entity, fast, 250, "cycle-end")]
    );
}

#[test]
fn resuming_a_phase_blend_preserves_clip_phase_and_restarts_its_exit_clock() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let step = add_asset(
        world,
        clip(
            1000,
            Loop,
            [translation(None, [(0, Vec3::ZERO), (1000, Vec3::X)])],
            &[],
        ),
    )
    .unwrap();
    let locomotion = AnimationNode::Blend1D(Blend1DNode {
        parameter: "rate".into(),
        samples: vec![(0.0, ClipNode::new(step).into())],
        time_sync: BlendTimeSync::Phase,
    });
    let hold = once(world, 1000, []);
    let root = machine(
        [("locomotion", locomotion), ("hold", hold)],
        vec![
            StateTransition {
                exit_time: Some(1.0),
                crossfade: ms(200),
                ..transition(0, 1)
            },
            StateTransition {
                conditions: vec![AnimCondition::Trigger {
                    parameter: "resume".into(),
                }],
                crossfade: ms(200),
                ..transition(1, 0)
            },
        ],
    );
    let graph = graph(
        world,
        root,
        [
            AnimParameter::new("rate", AnimParam::Float(0.0)),
            AnimParameter::new("resume", AnimParam::Trigger),
        ],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    app.step_fixed(ms(1050)).unwrap();
    assert_state(&app, entity, "hold", 50);
    set_parameter(&mut app, entity, "resume", AnimParam::Trigger);
    app.step_fixed(ms(50)).unwrap();
    assert_state(&app, entity, "locomotion", 50);
    assert!(
        pose(&app, entity)
            .translation
            .abs_diff_eq(Vec3::X * 0.1, EPSILON)
    );
    app.step_fixed(ms(949)).unwrap();
    assert_state(&app, entity, "locomotion", 999);
    app.step_fixed(ms(2)).unwrap();
    assert_state(&app, entity, "hold", 1);
}

#[test]
fn mutually_timed_phase_blends_advance_on_each_reentry() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_asset(world, clip(100, Loop, [], &[])).unwrap();
    let blend = || {
        AnimationNode::Blend2D(Blend2DNode {
            x_parameter: "x".into(),
            y_parameter: "y".into(),
            samples: vec![(Vec2::ZERO, ClipNode::new(clip).into())],
            time_sync: BlendTimeSync::Phase,
        })
    };
    let root = machine(
        [("a", blend()), ("b", blend())],
        vec![
            StateTransition {
                exit_time: Some(1.0),
                crossfade: ms(250),
                ..transition(0, 1)
            },
            StateTransition {
                exit_time: Some(1.0),
                crossfade: ms(250),
                ..transition(1, 0)
            },
        ],
    );
    let graph = graph(
        world,
        root,
        [
            AnimParameter::new("x", AnimParam::Float(0.0)),
            AnimParameter::new("y", AnimParam::Float(0.0)),
        ],
    );
    let entity = world.spawn(AnimationGraphPlayer::new(graph)).id();
    app.step_fixed(ms(325)).unwrap();
    assert_state(&app, entity, "b", 25);
}

#[test]
fn phase_sync_leaves_clips_with_unrepresentable_periods_on_their_own_clocks() {
    for (speed, expected) in [(f32::MIN_POSITIVE, 0.0), (f32::MAX, 1.0)] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let mut clip = |path| {
            add_asset(
                world,
                clip(
                    1000,
                    Once,
                    [track::<Transform3d>(
                        None,
                        path,
                        [(0, Value::F32(0.0)), (1000, Value::F32(1.0))],
                    )],
                    &[],
                ),
            )
            .unwrap()
        };
        let normal = ClipNode::new(clip("translation.x"));
        let independent = ClipNode {
            speed,
            ..ClipNode::new(clip("translation.y"))
        };
        let root = AnimationNode::Blend1D(Blend1DNode {
            parameter: "weight".into(),
            samples: vec![(0.0, normal.into()), (1.0, independent.into())],
            time_sync: BlendTimeSync::Phase,
        });
        let graph = graph(
            world,
            root,
            [AnimParameter::new("weight", AnimParam::Float(0.5))],
        );
        let entity = world
            .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
            .id();
        app.step_fixed(ms(250)).unwrap();
        assert!(player(&app, entity).error().is_none());
        assert_eq!(
            pose(&app, entity).translation,
            Vec3::new(0.25, expected, 0.0)
        );
    }
}

#[test]
fn subtree_mask_applies_fractional_joint_weights_to_the_pose() {
    use nara_asset::model::{ModelAsset, ModelNode};
    use nara_core::Affine3A;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let [spine, head, leg] = [
        "00000000-0000-4000-8000-000000000001",
        "00000000-0000-4000-8000-000000000002",
        "00000000-0000-4000-8000-000000000003",
    ]
    .map(|id| id.parse::<EntityUuid>().unwrap());
    let node = |id, parent| ModelNode {
        id,
        name: String::new(),
        parent,
        local_transform: Affine3A::IDENTITY,
        primitives: Vec::new(),
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };
    let model = ModelAsset::new(vec![
        node(head, Some(2)),
        node(leg, None),
        node(spine, None),
    ])
    .unwrap();
    let mask = BoneMask::from_subtree(&model, spine).unwrap();
    assert_eq!(mask.weight(Some(head)), 1.0);
    assert_eq!(mask.weight(Some(leg)), 0.0);
    assert!(matches!(
        mask.clone().with_joint_weight(head, f32::NAN),
        Err(AnimationGraphError::InvalidBoneWeight)
    ));
    let mask = mask.with_joint_weight(spine, 0.25).unwrap();
    let targets =
        [spine, head, leg].map(|id| (id, world.spawn(Transform3d::from_translation(Vec3::Y)).id()));
    let base = once(world, 100, []);
    let overlay = once(
        world,
        100,
        [spine, head, leg].map(|id| translation(Some(id), [(0, Vec3::X)])),
    );
    let graph = graph(
        world,
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(overlay),
            mask: Some(mask),
            mode: LayerMode::Override,
            weight: LayerWeight::Constant(1.0),
        }),
        [],
    );
    world.spawn((
        AnimationTargetEntities::new(targets.into()),
        AnimationGraphPlayer::new(graph),
    ));
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(
        pose(&app, targets[0].1).translation,
        Vec3::new(0.25, 0.75, 0.0)
    );
    assert_eq!(pose(&app, targets[1].1).translation, Vec3::X);
    assert_eq!(pose(&app, targets[2].1).translation, Vec3::Y);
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
fn layers_use_the_bound_pose_for_channels_omitted_by_the_base() {
    for mode in [LayerMode::Additive, LayerMode::Override] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let head_id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        let rest = Transform3d {
            translation: 2.0 * Vec3::Y,
            rotation: Quat::from_rotation_y(0.4),
            ..Transform3d::IDENTITY
        };
        let head = world.spawn(rest).id();
        let base = once(world, 100, [translation(None, [(0, Vec3::X)])]);
        let overlay = once(
            world,
            100,
            [
                translation(Some(head_id), [(0, Vec3::ZERO), (100, 4.0 * Vec3::X)]),
                rotation(Some(head_id), [(0, Quat::from_rotation_y(1.2))]),
            ],
        );
        let graph = graph(
            world,
            AnimationNode::AddLayer(AddLayerNode {
                base: Box::new(base),
                layer: Box::new(overlay),
                mask: None,
                mode,
                weight: LayerWeight::Parameter("aim".into()),
            }),
            [AnimParameter::new("aim", AnimParam::Float(0.0))],
        );
        let owner = world
            .spawn((
                Transform3d::IDENTITY,
                AnimationTargetEntities::new([(head_id, head)].into()),
                AnimationGraphPlayer::new(graph),
            ))
            .id();

        app.step_fixed(ms(50)).unwrap();
        assert_eq!(pose(&app, head), rest);
        set_parameter(&mut app, owner, "aim", AnimParam::Float(0.25));
        for (x, elapsed) in [(0.5, 50), (1.0, 50), (1.0, 50)] {
            app.step_fixed(ms(elapsed)).unwrap();
            assert!(player(&app, owner).error().is_none());
            let result = pose(&app, head);
            let (y, angle) = match mode {
                LayerMode::Additive => (2.0, 0.4),
                LayerMode::Override => (1.5, 0.6),
            };
            assert_eq!(result.translation, Vec3::new(x, y, 0.0), "{mode:?}");
            assert_rotation(result.rotation, Quat::from_rotation_y(angle));
        }
        set_parameter(&mut app, owner, "aim", AnimParam::Float(0.0));
        app.step_fixed(ms(10)).unwrap();
        assert_eq!(pose(&app, head), rest);
    }
}

#[test]
fn a_late_2d_axis_uses_the_rest_captured_before_a_whole_transform_write() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let whole = once(
        world,
        100,
        [track::<Transform2d>(
            None,
            "translation",
            [(0, Value::Vec2(Vec2::new(10.0, 20.0)))],
        )],
    );
    let empty = once(world, 100, []);
    let base = AnimationNode::Blend1D(Blend1DNode {
        parameter: "base".into(),
        samples: vec![(0.0, whole), (1.0, empty)],
        time_sync: BlendTimeSync::Independent,
    });
    let layer = once(
        world,
        100,
        [track::<Transform2d>(
            None,
            "translation.x",
            [(0, Value::F32(14.0))],
        )],
    );
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(base),
        layer: Box::new(layer),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Parameter("layer".into()),
    });
    let graph = graph(
        world,
        root,
        [
            AnimParameter::new("base", AnimParam::Float(0.0)),
            AnimParameter::new("layer", AnimParam::Float(0.0)),
        ],
    );
    let entity = world
        .spawn((
            Transform2d::from_xy(2.0, 3.0),
            AnimationGraphPlayer::new(graph),
        ))
        .id();
    for (base, layer, x) in [
        (0.0, 0.0, 10.0),
        (0.0, 0.5, 12.0),
        (1.0, 0.5, 8.0),
        (1.0, 0.0, 2.0),
    ] {
        set_parameter(&mut app, entity, "base", AnimParam::Float(base));
        set_parameter(&mut app, entity, "layer", AnimParam::Float(layer));
        app.step_fixed(ms(10)).unwrap();
        assert!(player(&app, entity).error().is_none());
        let actual = app.world().get::<Transform2d>(entity).unwrap().translation;
        assert_eq!(actual, Vec2::new(x, 20.0));
    }
}

#[test]
fn a_custom_2d_property_can_supply_its_own_rest_pose() {
    use nara_animation::PreparedPropertyWrite;

    let mut app = app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PropertyAppliers>()
        .register_prepared_with_rest(
            Transform2d::COMPONENT_ID,
            |_, entity, path, value| {
                let Value::F32(value) = *value else {
                    return Err(PropertyAnimationError::WrongValue(path.clone()));
                };
                Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
                    world.get_mut::<Transform2d>(entity).unwrap().translation.x = value;
                })))
            },
            |_, _, _| Ok(true),
            |_, _, _, _| Ok(Some(Value::F32(2.0))),
        );
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(once(world, 100, [])),
        layer: Box::new(once(
            world,
            100,
            [track::<Transform2d>(
                None,
                "virtual_x",
                [(0, Value::F32(10.0))],
            )],
        )),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(0.5),
    });
    let graph = graph(world, root, []);
    let entity = world
        .spawn((Transform2d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    app.step_fixed(ms(100)).unwrap();
    assert!(player(&app, entity).error().is_none());
    assert_eq!(
        app.world()
            .get::<Transform2d>(entity)
            .unwrap()
            .translation
            .x,
        6.0
    );
}

#[derive(nara_ecs::Component, Schema)]
#[schema(crate = "nara_reflect", id = "test.GraphRotation", version = 1)]
struct GraphRotation {
    channels: nara_core::Vec4,
}

#[test]
fn a_schema_binding_keeps_its_original_rest_when_its_authored_kind_changes() {
    use nara_core::Vec4;
    use nara_reflect::ComponentRegistryPlugin;
    use nara_scene::{RegisterSceneComponent, ScenePlugin};

    let mut app = app();
    app.add_plugins((ComponentRegistryPlugin, ScenePlugin))
        .unwrap();
    app.register_scene_component::<GraphRotation>().unwrap();
    let world = app.world_mut().unwrap();
    let mut authored = |value| {
        once(
            world,
            100,
            [track::<GraphRotation>(None, "channels", [(0, value)])],
        )
    };
    let shape = AnimationNode::Blend1D(Blend1DNode {
        parameter: "shape".into(),
        samples: vec![
            (0.0, authored(Value::Vec4(4.0 * Vec4::W))),
            (1.0, authored(Value::Quat(Quat::IDENTITY))),
        ],
        time_sync: BlendTimeSync::Independent,
    });
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(once(world, 100, [])),
        layer: Box::new(shape),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(0.5),
    });
    let graph = graph(
        world,
        root,
        [AnimParameter::new("shape", AnimParam::Float(0.0))],
    );
    let owners = [(); 2].map(|()| {
        world
            .spawn((
                GraphRotation {
                    channels: 2.0 * Vec4::W,
                },
                AnimationGraphPlayer::new(graph),
            ))
            .id()
    });

    for transitions in [[(0.0, 3.0), (1.0, 1.0)], [(1.0, 1.0), (0.0, 3.0)]] {
        for (owner, (shape, _)) in owners.into_iter().zip(transitions) {
            set_parameter(&mut app, owner, "shape", AnimParam::Float(shape));
        }
        app.step_fixed(ms(50)).unwrap();
        for (owner, (_, expected_w)) in owners.into_iter().zip(transitions) {
            assert!(player(&app, owner).error().is_none());
            assert_eq!(
                app.world().get::<GraphRotation>(owner).unwrap().channels,
                expected_w * Vec4::W
            );
        }
    }
}

#[test]
fn folding_does_not_bypass_a_custom_axes_validator() {
    use nara_animation::PreparedPropertyWrite;

    let mut app = app();
    let world = app.world_mut().unwrap();
    world.resource_mut::<PropertyAppliers>().register_prepared(
        Transform3d::COMPONENT_ID,
        |_, _, path, _| {
            if path.top_level_field() == Some("translation") {
                Ok(PreparedPropertyWrite::Unhandled)
            } else {
                Err(PropertyAnimationError::WrongValue(path.clone()))
            }
        },
        |_, _, _| Ok(true),
    );
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(once(world, 100, [translation(None, [(0, Vec3::ONE)])])),
        layer: Box::new(once(
            world,
            100,
            [track::<Transform3d>(
                None,
                "translation.x",
                [(0, Value::F32(5.0))],
            )],
        )),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(0.5),
    });
    let graph = graph(world, root, []);
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    app.step_fixed(ms(100)).unwrap();
    assert!(
        matches!(player(&app, entity).error(), Some(AnimationGraphError::Property(PropertyAnimationError::WrongValue(path))) if path.to_string() == "translation.x")
    );
    assert_eq!(pose(&app, entity), Transform3d::IDENTITY);
}

#[test]
fn an_enclosing_mask_applies_each_authored_axis_weight() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let whole: EntityUuid = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let axis: EntityUuid = "00000000-0000-4000-8000-000000000002".parse().unwrap();
    let inner = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(once(
            world,
            100,
            [translation(Some(whole), [(0, Vec3::new(4., 8., 0.))])],
        )),
        layer: Box::new(once(
            world,
            100,
            [track::<Transform3d>(
                Some(axis),
                "translation.x",
                [(0, Value::F32(12.0))],
            )],
        )),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(0.5),
    });
    let mask = BoneMask::default()
        .with_joint_weight(whole, 0.25)
        .unwrap()
        .with_joint_weight(axis, 0.75)
        .unwrap();
    let outer = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(once(world, 100, [])),
        layer: Box::new(inner),
        mask: Some(mask),
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(1.0),
    });
    let graph = graph(world, outer, []);
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    world
        .entity_mut(entity)
        .insert(AnimationTargetEntities::new(
            [(whole, entity), (axis, entity)].into(),
        ));

    app.step_fixed(ms(100)).unwrap();
    assert!(player(&app, entity).error().is_none());
    assert_eq!(pose(&app, entity).translation, Vec3::new(6., 2., 0.));
}

#[test]
fn additive_scale_blends_magnitudes_without_flipping_the_base() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let base = once(world, 100, []);
    let overlay = once(
        world,
        100,
        [track::<Transform3d>(
            None,
            "scale",
            [
                (0, Value::Vec3(Vec3::splat(2.0))),
                (100, Value::Vec3(Vec3::new(0.2, -2.0, 0.0))),
            ],
        )],
    );
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(base),
        layer: Box::new(overlay),
        mask: None,
        mode: LayerMode::Additive,
        weight: LayerWeight::Constant(0.5),
    });
    let graph = graph(world, root, []);
    let entity = world
        .spawn((
            Transform3d {
                scale: Vec3::new(2.0, -3.0, 1.0),
                ..Transform3d::IDENTITY
            },
            AnimationGraphPlayer::new(graph),
        ))
        .id();
    app.step_fixed(ms(100)).unwrap();
    assert!(
        pose(&app, entity)
            .scale
            .abs_diff_eq(Vec3::new(1.1, -3.0, 0.5), EPSILON)
    );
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
fn a_stopped_or_overflowing_cycle_never_reaches_a_positive_exit_time() {
    for speed in [0.0, f32::MIN_POSITIVE] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let frozen = add_asset(world, clip(100, Loop, [], &[])).unwrap();
        let released = once(world, 100, []);
        let root = machine(
            [
                (
                    "frozen",
                    ClipNode {
                        speed,
                        ..ClipNode::new(frozen)
                    }
                    .into(),
                ),
                ("released", released),
            ],
            vec![StateTransition {
                exit_time: Some(f32::MIN_POSITIVE),
                ..transition(0, 1)
            }],
        );
        let graph = graph(world, root, []);
        let entity = world.spawn(AnimationGraphPlayer::new(graph)).id();
        app.step_fixed(ms(100)).unwrap();
        assert_state(&app, entity, "frozen", 100);
    }
}

#[test]
fn interrupted_fade_preserves_current_weights_clip_progress_and_markers() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let mut make_clip = |x, markers: &[(u64, &str)]| {
        let clip = clip(
            1000,
            Once,
            [translation(
                None,
                [(0, Vec3::X * x), (1000, Vec3::X * (x + 1000.0))],
            )],
            markers,
        );
        add_asset(world, clip).unwrap()
    };
    let idle = make_clip(0.0, &[(52, "idle-kept")]);
    let run = make_clip(100.0, &[(25, "run-muted")]);
    let rule = |from, to, value| StateTransition {
        conditions: vec![AnimCondition::Bool {
            parameter: "moving".into(),
            value,
        }],
        crossfade: ms(100),
        ..transition(from, to)
    };
    let root = machine(
        [
            ("idle", ClipNode::new(idle).into()),
            ("run", ClipNode::new(run).into()),
        ],
        vec![rule(0, 1, true), rule(1, 0, false)],
    );
    let graph = graph(
        world,
        root,
        [AnimParameter::new("moving", AnimParam::Bool(false))],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    let mut cursor = messages(&app).get_cursor_current();
    app.step_fixed(ms(30)).unwrap();
    set_parameter(&mut app, entity, "moving", AnimParam::Bool(true));
    app.step_fixed(ms(20)).unwrap();
    assert_state(&app, entity, "run", 20);
    assert_eq!(pose(&app, entity).translation.x, 64.0);

    set_parameter(&mut app, entity, "moving", AnimParam::Bool(false));
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "idle", 10);
    // Idle resumes at 60 ms with weight 0.82. Run is at 30 ms with weight 0.18.
    assert!((pose(&app, entity).translation.x - 72.6).abs() < EPSILON);
    assert_eq!(
        cursor
            .read(messages(&app))
            .map(marker_fields)
            .collect::<Vec<_>>(),
        [event(entity, idle, 52, "idle-kept")]
    );
    app.step_fixed(ms(90)).unwrap();
    assert_eq!(pose(&app, entity).translation.x, 150.0);
}

#[test]
fn an_interrupted_rotation_fade_is_continuous_when_a_third_clip_enters() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let rest = once(world, 2000, [rotation(None, [(0, Quat::IDENTITY)])]);
    let turn = once(
        world,
        2000,
        [rotation(
            None,
            [(0, Quat::from_rotation_y(170.0_f32.to_radians()))],
        )],
    );
    let rule = |from, to| StateTransition {
        crossfade: ms(1000),
        conditions: vec![AnimCondition::Int {
            parameter: "target".into(),
            comparison: AnimComparison::Equal,
            value: to as i32,
        }],
        ..transition(from, to)
    };
    let root = machine(
        [("rest", rest.clone()), ("turn", turn), ("return", rest)],
        vec![rule(0, 1), rule(1, 2)],
    );
    let graph = graph(
        world,
        root,
        [AnimParameter::new("target", AnimParam::Int(0))],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    app.step_fixed(ms(1)).unwrap();
    set_parameter(&mut app, entity, "target", AnimParam::Int(1));
    app.step_fixed(ms(250)).unwrap();
    assert_rotation(
        pose(&app, entity).rotation,
        Quat::from_rotation_y(42.5_f32.to_radians()),
    );

    set_parameter(&mut app, entity, "target", AnimParam::Int(2));
    app.step_fixed(ms(1)).unwrap();
    assert_rotation(
        pose(&app, entity).rotation,
        Quat::from_rotation_y((42.5_f32 * 0.999).to_radians()),
    );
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
fn one_trigger_is_visible_to_parallel_machines_until_the_tick_commits() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let mut branches = |motion: PropertyTrack| {
        let quiet = once(world, 100, []);
        let changed = once(world, 100, [motion]);
        machine(
            [("quiet", quiet), ("changed", changed)],
            vec![StateTransition {
                conditions: vec![AnimCondition::Trigger {
                    parameter: "go".into(),
                }],
                ..transition(0, 1)
            }],
        )
    };
    let base = branches(translation(None, [(0, Vec3::X)]));
    let upper = branches(rotation(None, [(0, Quat::from_rotation_y(1.0))]));
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(base),
        layer: Box::new(upper),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(1.0),
    });
    let graph = graph(world, root, [AnimParameter::new("go", AnimParam::Trigger)]);
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    set_parameter(&mut app, entity, "go", AnimParam::Trigger);
    assert_eq!(
        player(&app, entity).parameter("go"),
        Some(AnimParam::Trigger)
    );
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "changed", 10);
    assert_eq!(pose(&app, entity).translation, Vec3::X);
    assert_rotation(pose(&app, entity).rotation, Quat::from_rotation_y(1.0));
    assert_eq!(player(&app, entity).parameter("go"), None);
}

#[test]
fn an_explicit_self_transition_restarts_the_clip_once_per_trigger() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let jump = once(
        world,
        100,
        [translation(None, [(0, Vec3::ZERO), (100, Vec3::X)])],
    );
    let root = machine(
        [("jump", jump)],
        vec![StateTransition {
            conditions: vec![AnimCondition::Trigger {
                parameter: "repeat".into(),
            }],
            ..transition(0, 0)
        }],
    );
    let graph = graph(
        world,
        root,
        [AnimParameter::new("repeat", AnimParam::Trigger)],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    app.step_fixed(ms(60)).unwrap();
    assert_state(&app, entity, "jump", 60);
    set_parameter(&mut app, entity, "repeat", AnimParam::Trigger);
    for elapsed in [10, 20] {
        app.step_fixed(ms(10)).unwrap();
        assert_state(&app, entity, "jump", elapsed);
        assert_eq!(pose(&app, entity).translation.x, elapsed as f32 / 100.0);
    }
}

#[test]
fn a_full_override_mutes_base_markers_while_its_clock_advances() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let base = add_asset(
        world,
        clip(
            100,
            Once,
            [translation(None, [(0, Vec3::ZERO), (100, Vec3::X)])],
            &[(5, "muted"), (15, "unmuted")],
        ),
    )
    .unwrap();
    let overlay = add_asset(
        world,
        clip(
            100,
            Once,
            [translation(None, [(0, Vec3::Y)])],
            &[(5, "override")],
        ),
    )
    .unwrap();
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(ClipNode::new(base).into()),
        layer: Box::new(ClipNode::new(overlay).into()),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Parameter("weight".into()),
    });
    let graph = graph(
        world,
        root,
        [AnimParameter::new("weight", AnimParam::Float(1.0))],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    let mut cursor = messages(&app).get_cursor_current();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(
        cursor
            .read(messages(&app))
            .map(marker_fields)
            .collect::<Vec<_>>(),
        [event(entity, overlay, 5, "override")]
    );
    set_parameter(&mut app, entity, "weight", AnimParam::Float(0.0));
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation, Vec3::X * 0.2);
    assert_eq!(
        cursor
            .read(messages(&app))
            .map(marker_fields)
            .collect::<Vec<_>>(),
        [event(entity, base, 15, "unmuted")]
    );
}

#[test]
fn filtered_fade_markers_do_not_spend_the_event_budget() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let muted = once(world, 2000, []);
    let markers: Vec<_> = (1..=1025)
        .map(|time| (time, "quiet"))
        .chain([(1500, "loud")])
        .collect();
    let incoming = add_asset(world, clip(2000, Once, [], &markers)).unwrap();
    let root = machine(
        [
            ("muted", muted),
            ("incoming", ClipNode::new(incoming).into()),
        ],
        vec![StateTransition {
            crossfade: ms(2000),
            ..transition(0, 1)
        }],
    );
    let graph = graph(world, root, []);
    let mut player = AnimationGraphPlayer::new(graph);
    player.set_marker_threshold(0.6).unwrap();
    let entity = world.spawn(player).id();
    let mut cursor = messages(&app).get_cursor_current();
    app.step_fixed(ms(1800)).unwrap();
    assert_eq!(
        cursor
            .read(messages(&app))
            .map(marker_fields)
            .collect::<Vec<_>>(),
        [event(entity, incoming, 1500, "loud")]
    );
}

#[test]
fn capped_graph_markers_are_kept_in_crossing_order_across_branches() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let late: Vec<_> = (500..1524).map(|time| (time, "late")).collect();
    let a = add_asset(world, clip(2000, Loop, [], &late)).unwrap();
    let b = add_asset(world, clip(2000, Once, [], &[(100, "early")])).unwrap();
    let root = AnimationNode::Blend1D(Blend1DNode {
        parameter: "blend".into(),
        time_sync: BlendTimeSync::Independent,
        samples: vec![
            (0.0, ClipNode::new(a).into()),
            (1.0, ClipNode::new(b).into()),
        ],
    });
    let graph = graph(
        world,
        root,
        [AnimParameter::new("blend", AnimParam::Float(0.5))],
    );
    let entity = world.spawn(AnimationGraphPlayer::new(graph)).id();
    let mut cursor = messages(&app).get_cursor_current();
    // Uncompetitive markers in the first clip could exhaust the shared scan budget.
    app.step_fixed(ms(150_000)).unwrap();
    let mut emitted = cursor.read(messages(&app));
    assert_eq!(
        emitted.next().map(marker_fields),
        Some(event(entity, b, 100, "early"))
    );
    let late: Vec<_> = emitted.map(|event| event.time).collect();
    assert_eq!(late.len(), 1023);
    assert_eq!(late.first(), Some(&ms(500)));
    assert_eq!(late.last(), Some(&ms(1522)));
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
            cursor
                .read(messages(&app))
                .map(marker_fields)
                .collect::<Vec<_>>(),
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
        .map(marker_fields)
        .partition(|event| event.0 == default);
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
fn a_planar_root_publishes_motion_and_keeps_unextracted_visual_channels() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let bob = Vec3::Y * 2.0;
    let walk = Vec3::Z * 4.0;
    let yaw = Quat::from_rotation_y(0.7);
    let tilt = Quat::from_rotation_x(0.3);
    let clip = once(
        world,
        100,
        [
            translation(None, [(0, Vec3::ZERO), (100, walk + bob)]),
            rotation(None, [(0, Quat::IDENTITY), (100, yaw * tilt)]),
        ],
    );
    let graph = graph(world, clip, []);
    let owner = world
        .spawn((
            Transform3d::IDENTITY,
            AnimationGraphPlayer::new(graph),
            RootMotion3d::default().with_mode(RootMotionMode::PlanarXZAndYaw),
        ))
        .id();
    app.step_fixed(ms(100)).unwrap();
    let delta = app.world().get::<RootMotion3d>(owner).unwrap().delta();
    assert!(delta.translation.abs_diff_eq(walk, EPSILON));
    assert_rotation(delta.rotation, yaw);
    assert!(pose(&app, owner).translation.abs_diff_eq(bob, EPSILON));
    assert_rotation(pose(&app, owner).rotation, tilt);
}

#[test]
fn a_controller_can_accumulate_planar_delta_on_the_graph_owner() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let movement = Vec3::new(4.0, 2.0, 0.0);
    let clip = once(
        world,
        100,
        [translation(None, [(0, Vec3::ZERO), (100, movement)])],
    );
    let base = once(world, 100, []);
    let graph = graph(
        world,
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(clip),
            mask: None,
            mode: LayerMode::Override,
            weight: LayerWeight::Parameter("layer".into()),
        }),
        [AnimParameter::new("layer", AnimParam::Float(0.5))],
    );
    let owner = world
        .spawn((
            Transform3d::from_translation(Vec3::Z * 5.0),
            AnimationGraphPlayer::new(graph),
            RootMotion3d::default().with_mode(RootMotionMode::PlanarXZAndYaw),
        ))
        .id();
    for _ in 0..2 {
        app.step_fixed(ms(50)).unwrap();
        let world = app.world_mut().unwrap();
        let motion = world.get_mut::<RootMotion3d>(owner).unwrap().take_delta();
        world.get_mut::<Transform3d>(owner).unwrap().translation += motion.translation;
    }
    assert_eq!(
        pose(&app, owner).translation,
        movement * 0.5 + Vec3::Z * 5.0
    );
    set_parameter(&mut app, owner, "layer", AnimParam::Float(0.0));
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, owner).translation, Vec3::new(2.0, 0.0, 5.0));
}

#[test]
fn a_planar_owner_layers_yaw_free_clip_and_rest_tilt() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let yaw = Quat::from_rotation_y(FRAC_PI_2);
    let pitch = Quat::from_rotation_x(FRAC_PI_2);
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(once(world, 100, [])),
        layer: Box::new(once(world, 100, [rotation(None, [(0, yaw * pitch)])])),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(0.5),
    });
    let graph = graph(world, root, []);
    let owner = world
        .spawn((
            Transform3d {
                rotation: yaw,
                ..Transform3d::IDENTITY
            },
            RootMotion3d::default().with_mode(RootMotionMode::PlanarXZAndYaw),
            AnimationGraphPlayer::new(graph),
        ))
        .id();

    app.step_fixed(ms(100)).unwrap();
    assert!(player(&app, owner).error().is_none());
    assert_rotation(
        pose(&app, owner).rotation,
        yaw * Quat::from_rotation_x(FRAC_PI_4),
    );
}

#[test]
fn owner_planar_root_crossfades_tilt_independently_of_authored_yaw() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let yaw = Quat::from_rotation_y(0.7);
    let lean = Quat::from_rotation_x(0.8);
    let bank = Quat::from_rotation_z(-0.5);
    let left = once(world, 1000, [rotation(None, [(0, lean)])]);
    let right = once(
        world,
        1000,
        [rotation(None, [(0, Quat::from_rotation_y(PI) * bank)])],
    );
    let root = machine(
        [("left", left), ("right", right)],
        vec![StateTransition {
            conditions: vec![AnimCondition::Trigger {
                parameter: "turn".into(),
            }],
            crossfade: ms(200),
            ..transition(0, 1)
        }],
    );
    let graph = graph(
        world,
        root,
        [AnimParameter::new("turn", AnimParam::Trigger)],
    );
    let owner = world
        .spawn((
            Transform3d {
                rotation: yaw,
                ..Transform3d::IDENTITY
            },
            AnimationGraphPlayer::new(graph),
            RootMotion3d::default().with_mode(RootMotionMode::PlanarXZAndYaw),
        ))
        .id();

    app.step_fixed(ms(100)).unwrap();
    assert_rotation(pose(&app, owner).rotation, yaw * lean);
    set_parameter(&mut app, owner, "turn", AnimParam::Trigger);
    app.step_fixed(ms(100)).unwrap();
    assert_state(&app, owner, "right", 100);
    assert_rotation(pose(&app, owner).rotation, yaw * lean.slerp(bank, 0.5));
    assert_eq!(
        app.world().get::<RootMotion3d>(owner).unwrap().delta(),
        RootMotionDelta::IDENTITY
    );
}

#[test]
fn a_root_track_uses_the_mask_weight_of_its_authored_alias() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let root_id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let base = once(world, 100, []);
    let overlay = once(
        world,
        100,
        [translation(
            Some(root_id),
            [(0, Vec3::ZERO), (100, Vec3::X)],
        )],
    );
    let mask = BoneMask::new([]).with_joint_weight(root_id, 0.25).unwrap();
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(base),
        layer: Box::new(overlay),
        mask: Some(mask),
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(1.0),
    });
    let graph = graph(world, root, []);
    let owner = world
        .spawn((
            Transform3d::IDENTITY,
            RootMotion3d::default(),
            AnimationGraphPlayer::new(graph),
        ))
        .id();
    world
        .entity_mut(owner)
        .insert(AnimationTargetEntities::new([(root_id, owner)].into()));

    app.step_fixed(ms(100)).unwrap();
    let root_motion = app.world().get::<RootMotion3d>(owner).unwrap();
    assert_eq!(root_motion.delta().translation, 0.25 * Vec3::X);
    assert_eq!(pose(&app, owner), Transform3d::IDENTITY);
}

#[test]
fn a_masked_root_motion_blend_weights_each_authored_alias() {
    for mode in [LayerMode::Additive, LayerMode::Override] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let first = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        let second = "00000000-0000-4000-8000-000000000002".parse().unwrap();
        let base = once(
            world,
            100,
            [translation(None, [(0, Vec3::ZERO), (100, Vec3::Z)])],
        );
        let left = once(
            world,
            100,
            [translation(
                Some(first),
                [(0, Vec3::ZERO), (100, Vec3::X * 2.0)],
            )],
        );
        let right = once(
            world,
            100,
            [translation(Some(second), [(0, Vec3::ZERO), (100, Vec3::X)])],
        );
        let overlay = AnimationNode::Blend1D(Blend1DNode {
            parameter: "alias".into(),
            samples: vec![(0.0, left), (1.0, right)],
            time_sync: BlendTimeSync::Independent,
        });
        let mask = BoneMask::new([first])
            .with_joint_weight(second, 0.2)
            .unwrap();
        let root = AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(overlay),
            mask: Some(mask),
            mode,
            weight: LayerWeight::Constant(1.0),
        });
        let graph = graph(
            world,
            root,
            [AnimParameter::new("alias", AnimParam::Float(0.99))],
        );
        let owner = world
            .spawn((
                Transform3d::IDENTITY,
                RootMotion3d::default(),
                AnimationGraphPlayer::new(graph),
            ))
            .id();
        world.entity_mut(owner).insert(AnimationTargetEntities::new(
            [(first, owner), (second, owner)].into(),
        ));

        app.step_fixed(ms(100)).unwrap();
        assert!(player(&app, owner).error().is_none());
        let delta = app.world().get::<RootMotion3d>(owner).unwrap().delta();
        let x = 0.01 * 2.0 + 0.99 * 0.2;
        let z = match mode {
            LayerMode::Additive => 1.0,
            LayerMode::Override => 1.0 - (0.01 + 0.99 * 0.2),
        };
        assert!(
            delta.translation.abs_diff_eq(Vec3::new(x, 0.0, z), EPSILON),
            "{mode:?}: {delta:?}"
        );
    }
}

#[test]
fn an_enclosing_root_mask_scales_the_result_of_a_nested_override() {
    for inner_weight in [None, Some(0.5)] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let alias = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        let mut motion = |delta| {
            once(
                world,
                100,
                [translation(Some(alias), [(0, Vec3::ZERO), (100, delta)])],
            )
        };
        let inner = AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(motion(Vec3::Z)),
            layer: Box::new(motion(Vec3::X)),
            mask: inner_weight
                .map(|weight| BoneMask::new([]).with_joint_weight(alias, weight).unwrap()),
            mode: LayerMode::Override,
            weight: LayerWeight::Constant(1.0),
        });
        let empty = once(world, 100, []);
        let outer = AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(empty),
            layer: Box::new(inner),
            mask: Some(BoneMask::new([]).with_joint_weight(alias, 0.5).unwrap()),
            mode: LayerMode::Override,
            weight: LayerWeight::Constant(1.0),
        });
        let graph = graph(world, outer, []);
        let owner = world
            .spawn((
                Transform3d::IDENTITY,
                RootMotion3d::default(),
                AnimationGraphPlayer::new(graph),
            ))
            .id();
        world
            .entity_mut(owner)
            .insert(AnimationTargetEntities::new([(alias, owner)].into()));

        app.step_fixed(ms(100)).unwrap();
        assert!(player(&app, owner).error().is_none());
        let delta = app.world().get::<RootMotion3d>(owner).unwrap().delta();
        assert_eq!(
            delta.translation,
            0.5 * Vec3::Z.lerp(Vec3::X, inner_weight.unwrap_or(1.0))
        );
    }
}

#[test]
fn an_empty_layer_with_a_masked_root_keeps_the_enclosing_base_motion() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let arm = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let walk = once(
        world,
        100,
        [translation(None, [(0, Vec3::ZERO), (100, 10.0 * Vec3::Z)])],
    );
    let empty = once(world, 100, []);
    let wave = once(
        world,
        100,
        [
            translation(None, [(0, Vec3::ZERO), (100, 10.0 * Vec3::X)]),
            translation(Some(arm), [(0, Vec3::Y)]),
        ],
    );
    let inner = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(empty),
        layer: Box::new(wave),
        mask: Some(BoneMask::new([arm])),
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(1.0),
    });
    let outer = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(walk),
        layer: Box::new(inner),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(1.0),
    });
    let graph = graph(world, outer, []);
    let joint = world.spawn(Transform3d::IDENTITY).id();
    let owner = world
        .spawn((
            Transform3d::IDENTITY,
            RootMotion3d::default(),
            AnimationGraphPlayer::new(graph),
            AnimationTargetEntities::new([(arm, joint)].into()),
        ))
        .id();

    app.step_fixed(ms(100)).unwrap();
    assert!(player(&app, owner).error().is_none());
    assert_eq!(pose(&app, joint).translation, Vec3::Y);
    let delta = app.world().get::<RootMotion3d>(owner).unwrap().delta();
    assert_eq!(delta.translation, 10.0 * Vec3::Z);
}

#[test]
fn an_empty_layer_applies_its_weight_before_the_enclosing_root_mask() {
    for mode in [LayerMode::Override, LayerMode::Additive] {
        for (weight, local) in [(0.5, None), (1.0, Some(0.5)), (0.5, Some(0.5))] {
            let mut app = app();
            let world = app.world_mut().unwrap();
            let alias = "00000000-0000-4000-8000-000000000001".parse().unwrap();
            let lower = once(
                world,
                100,
                [translation(None, [(0, Vec3::ZERO), (100, 10.0 * Vec3::Z)])],
            );
            let upper = once(
                world,
                100,
                [translation(
                    Some(alias),
                    [(0, Vec3::ZERO), (100, 10.0 * Vec3::X)],
                )],
            );
            let empty = once(world, 100, []);
            let mask = |weight| {
                BoneMask::default()
                    .with_joint_weight(alias, weight)
                    .unwrap()
            };
            let inner = AnimationNode::AddLayer(AddLayerNode {
                base: Box::new(empty),
                layer: Box::new(upper),
                mask: local.map(mask),
                mode,
                weight: LayerWeight::Constant(weight),
            });
            let owners = [None, Some(1.0), Some(0.5)].map(|enclosing| {
                let outer = AnimationNode::AddLayer(AddLayerNode {
                    base: Box::new(lower.clone()),
                    layer: Box::new(inner.clone()),
                    mask: enclosing.map(mask),
                    mode: LayerMode::Override,
                    weight: LayerWeight::Constant(1.0),
                });
                let graph = graph(world, outer, []);
                let owner = world
                    .spawn((RootMotion3d::default(), AnimationGraphPlayer::new(graph)))
                    .id();
                world
                    .entity_mut(owner)
                    .insert(AnimationTargetEntities::new([(alias, owner)].into()));
                (owner, enclosing.unwrap_or(1.0))
            });

            app.step_fixed(ms(100)).unwrap();
            for (owner, enclosing) in owners {
                assert!(player(&app, owner).error().is_none());
                let delta = app.world().get::<RootMotion3d>(owner).unwrap().delta();
                let x = 10.0 * weight * local.unwrap_or(1.0) * enclosing;
                let z = 10.0 * (1.0 - enclosing);
                assert_eq!(delta.translation, Vec3::new(x, 0.0, z), "{mode:?}");
            }
        }
    }
}

#[test]
fn a_full_owner_mask_preserves_the_blend_of_idle_and_root_motion() {
    for mask in [None, Some(BoneMask::default().with_owner())] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let base = once(
            world,
            100,
            [translation(None, [(0, Vec3::ZERO), (100, Vec3::Z)])],
        );
        let idle = once(world, 100, []);
        let move_x = once(
            world,
            100,
            [translation(None, [(0, Vec3::ZERO), (100, Vec3::X)])],
        );
        let layer = AnimationNode::Blend1D(Blend1DNode {
            parameter: "move".into(),
            samples: vec![(0.0, idle), (1.0, move_x)],
            time_sync: BlendTimeSync::Independent,
        });
        let root = AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(layer),
            mask,
            mode: LayerMode::Override,
            weight: LayerWeight::Constant(1.0),
        });
        let graph = graph(
            world,
            root,
            [AnimParameter::new("move", AnimParam::Float(0.5))],
        );
        let owner = world
            .spawn((
                Transform3d::IDENTITY,
                RootMotion3d::default(),
                AnimationGraphPlayer::new(graph),
            ))
            .id();
        app.step_fixed(ms(100)).unwrap();
        assert!(player(&app, owner).error().is_none());
        assert_eq!(
            app.world()
                .get::<RootMotion3d>(owner)
                .unwrap()
                .delta()
                .translation,
            0.5 * Vec3::X
        );
    }
}

#[test]
fn an_enclosing_mask_that_rejects_the_top_root_does_not_revive_the_lower_root() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let lower = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let upper = "00000000-0000-4000-8000-000000000002".parse().unwrap();
    let mut motion = |alias| {
        once(
            world,
            100,
            [translation(Some(alias), [(0, Vec3::ZERO), (100, Vec3::X)])],
        )
    };
    let inner = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(motion(lower)),
        layer: Box::new(motion(upper)),
        mask: None,
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(1.0),
    });
    let outer = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(once(world, 100, [])),
        layer: Box::new(inner),
        mask: Some(BoneMask::new([lower])),
        mode: LayerMode::Override,
        weight: LayerWeight::Constant(1.0),
    });
    let graph = graph(world, outer, []);
    let owner = world
        .spawn((
            Transform3d::IDENTITY,
            RootMotion3d::default(),
            AnimationGraphPlayer::new(graph),
        ))
        .id();
    world.entity_mut(owner).insert(AnimationTargetEntities::new(
        [(lower, owner), (upper, owner)].into(),
    ));
    app.step_fixed(ms(100)).unwrap();
    assert!(player(&app, owner).error().is_none());
    assert_eq!(
        app.world().get::<RootMotion3d>(owner).unwrap().delta(),
        RootMotionDelta::IDENTITY
    );
}

#[test]
fn disabling_a_layer_discards_morph_slots_that_no_longer_exist() {
    for remove_component in [false, true] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let base = once(
            world,
            100,
            [translation(None, [(0, Vec3::ZERO), (100, Vec3::X)])],
        );
        let upper = once(
            world,
            100,
            [track::<MorphWeights3d>(
                None,
                "weights[1]",
                [(0, Value::F32(1.0))],
            )],
        );
        let root = AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(upper),
            mask: None,
            mode: LayerMode::Override,
            weight: LayerWeight::Parameter("layer".into()),
        });
        let graph = graph(
            world,
            root,
            [AnimParameter::new("layer", AnimParam::Float(1.0))],
        );
        let entity = world
            .spawn((
                Transform3d::IDENTITY,
                MorphWeights3d {
                    weights: vec![0.25, 0.0],
                },
                AnimationGraphPlayer::new(graph),
            ))
            .id();
        app.step_fixed(ms(20)).unwrap();
        assert_eq!(weights(&app, entity), [0.25, 1.0]);
        let world = app.world_mut().unwrap();
        if remove_component {
            world.entity_mut(entity).remove::<MorphWeights3d>();
        } else {
            world
                .get_mut::<MorphWeights3d>(entity)
                .unwrap()
                .weights
                .truncate(1);
        }
        set_parameter(&mut app, entity, "layer", AnimParam::Float(0.0));
        app.step_fixed(ms(20)).unwrap();
        assert!(player(&app, entity).error().is_none());
        assert_eq!(pose(&app, entity).translation, Vec3::X * 0.4);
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
        cursor
            .read(messages(&app))
            .map(marker_fields)
            .collect::<Vec<_>>(),
        [event(entity, deform, 5, "deform")]
    );
}

#[cfg(all(feature = "cook", feature = "runtime"))]
#[test]
fn source_loader_bakes_a_graph_and_requests_its_clip() {
    use nara_asset::{
        AssetAppExt, AssetProductRef, AssetServer, Assets, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource, load_asset_product_sync,
        source::{MemoryAssetSource, asset_product_path},
    };

    use nara_animation::{
        PropertyAnimationClip,
        graph::{AnimationGraph, AnimationGraphPlayer},
    };

    let graph = AssetProductRef::named(SOURCE_TEST_CLIP.source_id(), "graph").unwrap();
    let mut files = MemoryAssetSource::default();
    files
        .insert(
            &asset_product_path(graph),
            format!(
                r#"AnimationGraph(root: Clip((clip: Asset("{}"))))"#,
                SOURCE_TEST_CLIP.source_id()
            )
            .into_bytes(),
        )
        .unwrap();
    files
        .insert(
            &asset_product_path(SOURCE_TEST_CLIP),
            b"PropertyAnimationClip(duration_ns: 20, tracks: [])",
        )
        .unwrap();
    let mut app = app();
    app.set_asset_source(RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Source,
        files,
        [
            (graph, NpakEntryKind::AnimationGraph),
            (SOURCE_TEST_CLIP, NpakEntryKind::PropertyAnimation),
        ],
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<AnimationGraph>(world, graph).unwrap();
    assert_eq!(
        world
            .resource::<Assets<AnimationGraph>>()
            .get(handle)
            .unwrap()
            .clip_dependencies(),
        &[SOURCE_TEST_CLIP]
    );
    world.spawn(AnimationGraphPlayer::new(handle));
    app.step_fixed(ms(10)).unwrap();
    assert!(
        app.world()
            .resource::<AssetServer>()
            .get_product_handle::<PropertyAnimationClip>(SOURCE_TEST_CLIP)
            .is_some()
    );
}

#[cfg(feature = "authoring")]
const SOURCE_TEST_CLIP: nara_asset::AssetProductRef = nara_asset::AssetProductRef::primary(
    match nara_core::AssetId::try_from_uuid(uuid::Uuid::from_u128(1)) {
        Ok(id) => id,
        Err(_) => panic!("fixture asset ID"),
    },
);

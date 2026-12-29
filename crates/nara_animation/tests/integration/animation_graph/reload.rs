use super::*;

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
    // The display clock owns smoothed ECS writes.
    graph_player.clock = SimClock::Virtual;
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
            Transform::IDENTITY,
            MorphWeights3d { weights: vec![0.0] },
            graph_player,
        ))
        .id();
    app.update_with_delta(ms(10)).unwrap();
    app.update_with_delta(ms(10)).unwrap();
    let outgoing = pose(&app, entity);
    assert!((outgoing.translation.x - 12.0).abs() < EPSILON);

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<AnimationGraph>>()
        .insert(handle, replacement);
    app.update_with_delta(ms(10)).unwrap();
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

    app.update_with_delta(ms(50)).unwrap();
    // Halfway, the old 100 units/s contributes 5 units before the offset's 0.5 decay.
    assert!((pose(&app, entity).translation.x - 23.5).abs() < EPSILON);
    assert_rotation(pose(&app, entity).rotation, Quat::from_rotation_y(1.5));
    assert!((weights(&app, entity)[0] - 0.5).abs() < EPSILON);
    app.update_with_delta(ms(50)).unwrap();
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
        [track::<Transform>(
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
    // The display clock owns smoothed ECS writes.
    graph_player.clock = SimClock::Virtual;
    graph_player.set_hot_reload_blend_duration(ms(100));
    let entity = world.spawn((Transform::IDENTITY, graph_player)).id();
    app.update_with_delta(ms(10)).unwrap();
    app.update_with_delta(ms(10)).unwrap();
    let outgoing = pose(&app, entity).translation;

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<AnimationGraph>>()
        .insert(handle, replacement);
    app.update_with_delta(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation, outgoing);
    app.update_with_delta(ms(50)).unwrap();
    assert_eq!(player(&app, entity).current_state(), Some("still"));
    let halfway = pose(&app, entity).translation;
    // X finishes at the last sample of the new state. Y returns to its rest pose.
    assert!((halfway.x - 23.5).abs() < EPSILON);
    assert!((halfway.y - 13.5).abs() < EPSILON);
    app.update_with_delta(ms(50)).unwrap();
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
        [track::<Transform>(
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
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(handle)))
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
    assert_eq!(pose(&app, entity).translation.x, 10.0);
    assert_eq!(
        player(&app, entity).presented_property(entity, Transform::COMPONENT_ID, "translation"),
        Some(&Value::Vec3(3.0 * Vec3::X))
    );
    assert_eq!(
        state_events(&mut app)
            .into_iter()
            .map(|event| event.name)
            .collect::<Vec<_>>(),
        ["old-exit", "new-enter"]
    );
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

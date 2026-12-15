use super::*;

#[test]
fn named_travel_and_cross_fade_commit_only_after_the_pose_can_be_written() {
    use AnimationStateEventKind::{Enter, Exit};
    use nara_animation::graph::StateMachineBuilder;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let idle = once(world, 100, [translation(None, [(0, Vec3::ZERO)])]);
    let run = once(world, 100, [translation(None, [(0, Vec3::X * 10.0)])]);
    let mut machine = StateMachineBuilder::new();
    machine
        .add_state(event_state("idle", idle))
        .unwrap()
        .add_state(event_state("run", run))
        .unwrap()
        .alias("moving", ["run"])
        .unwrap()
        .transition_from_alias(
            "moving",
            "idle",
            [AnimCondition::Trigger {
                parameter: "stop".into(),
            }],
            None,
            Duration::ZERO,
        )
        .unwrap();
    let root = machine.build("idle").unwrap();
    let graph = graph(
        world,
        root,
        [AnimParameter::new("stop", AnimParam::Trigger)],
    );
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(
        player(&app, entity)
            .machine("root")
            .unwrap()
            .states()
            .collect::<Vec<_>>(),
        ["idle", "run"]
    );
    assert_eq!(state_events(&mut app).len(), 1);

    let world = app.world_mut().unwrap();
    world.entity_mut(entity).remove::<Transform3d>();
    world
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .cross_fade_state("root", "run", ms(40))
        .unwrap();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(player(&app, entity).current_state(), Some("idle"));
    assert!(state_events(&mut app).is_empty());

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(Transform3d::IDENTITY);
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "run", 10);
    assert!(
        pose(&app, entity)
            .translation
            .abs_diff_eq(Vec3::X * 2.5, EPSILON)
    );
    let events = state_events(&mut app);
    assert_eq!(
        events
            .iter()
            .map(|event| (event.state.as_str(), event.kind))
            .collect::<Vec<_>>(),
        [("idle", Exit), ("run", Enter)]
    );

    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .trigger_param("stop")
        .unwrap();
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "idle", 10);
    assert_eq!(state_events(&mut app).len(), 2);
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .travel_state("root", "run")
        .unwrap();
    app.step_fixed(ms(10)).unwrap();
    assert_state(&app, entity, "run", 10);
    assert_eq!(pose(&app, entity).translation, Vec3::X * 10.0);
    assert_eq!(state_events(&mut app).len(), 2);
    app.step_fixed(ms(10)).unwrap();
    assert!(state_events(&mut app).is_empty());
}

#[test]
fn inactive_nested_machine_travel_survives_rollback_until_the_machine_is_entered() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let idle = once(world, 100, [translation(None, [(0, Vec3::ZERO)])]);
    let charge = once(world, 100, [translation(None, [(0, Vec3::X)])]);
    let attack = once(world, 100, [translation(None, [(0, Vec3::Y)])]);
    let combat = machine([("charge", charge), ("attack", attack)], Vec::new());
    let root = machine([("idle", idle), ("combat", combat)], Vec::new());
    let graph = graph(world, root, []);
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    app.step_fixed_simulation(ms(10)).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .travel_state("combat", "attack")
        .unwrap();
    app.step_fixed_simulation(ms(10)).unwrap();
    assert_eq!(
        player(&app, entity)
            .machine("root/combat")
            .unwrap()
            .current_state(),
        None
    );
    let saved = app.capture_fixed_timeline().unwrap();
    let bytes = |app: &App| {
        let mut out = nara_app::FixedBytes::new(&|entity| Some(entity.to_bits()));
        app.encode_fixed_checkpoints(&[entity], &mut out);
        out.finish()
    };
    let before = bytes(&app);
    let mut expected = None;
    for _ in 0..3 {
        app.restore_fixed_timeline(&saved).unwrap();
        assert_eq!(bytes(&app), before);
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationGraphPlayer>(entity)
            .unwrap()
            .travel_state("root", "combat")
            .unwrap();
        app.step_fixed_simulation(ms(10)).unwrap();
        let player = player(&app, entity);
        assert_eq!(player.current_state(), Some("combat"));
        assert_eq!(
            player.machine("combat").unwrap().current_state(),
            Some("attack")
        );
        assert_eq!(pose(&app, entity).translation, Vec3::Y);
        let after = bytes(&app);
        assert_ne!(before, after);
        assert_eq!(expected.get_or_insert(after.clone()), &after);
    }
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
fn parent_exit_time_uses_pending_child_travel_before_first_sample() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let short = once(world, 10, [translation(None, [(0, Vec3::ZERO)])]);
    let long = once(
        world,
        1000,
        [translation(
            None,
            [(0, Vec3::ZERO), (1000, Vec3::X * 1000.0)],
        )],
    );
    let child = machine([("short", short.clone()), ("long", long)], vec![]);
    let root = machine(
        [("child", child), ("done", short)],
        vec![StateTransition {
            exit_time: Some(1.0),
            ..transition(0, 1)
        }],
    );
    let mut instance = AnimationGraphPlayer::new(graph(world, root, []));
    instance.travel_state("child", "long").unwrap();
    let entity = world.spawn((Transform3d::IDENTITY, instance)).id();
    app.step_fixed(ms(20)).unwrap();
    assert_state(&app, entity, "child", 20);
    let child = player(&app, entity).machine("child").unwrap();
    assert_eq!(child.current_state(), Some("long"));
    assert_eq!(child.state_elapsed(), Some(ms(20)));
    assert!(
        pose(&app, entity)
            .translation
            .abs_diff_eq(Vec3::X * 20.0, EPSILON)
    );
}

#[test]
fn literal_machine_segments_survive_reload_and_distinguish_nested_paths() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = once(world, 100, [translation(None, [(0, Vec3::ZERO)])]);
    let child = machine([("idle", clip.clone()), ("attack", clip)], vec![]);
    let nested = machine([("Melee", child.clone())], vec![]);
    let root = machine(
        [("Combat/Melee", child.clone()), ("Combat", nested.clone())],
        vec![],
    );
    let handle = graph(world, root, []);
    let mut instance = AnimationGraphPlayer::new(handle);
    let literal = &["Combat/Melee"];
    instance.travel_state_segments(literal, "attack").unwrap();
    instance.travel_state("root/Combat/Melee", "idle").unwrap();
    let entity = world.spawn((Transform3d::IDENTITY, instance)).id();
    app.step_fixed(ms(10)).unwrap();
    let instance = player(&app, entity);
    assert_eq!(
        instance.machine_segments(&[]).unwrap().current_state(),
        Some("Combat/Melee")
    );
    assert_eq!(
        instance.machine_segments(literal).unwrap().current_state(),
        Some("attack")
    );
    assert_eq!(
        instance.machine("Combat/Melee").unwrap().current_state(),
        None
    );
    let world = app.world_mut().unwrap();
    world
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .cross_fade_state_segments(literal, "idle", ms(40))
        .unwrap();
    let replacement = machine([("Combat", nested), ("Combat/Melee", child)], vec![]);
    world
        .resource_mut::<Assets<AnimationGraph>>()
        .insert(handle, AnimationGraph::new(replacement, []).unwrap());
    app.step_fixed(ms(10)).unwrap();
    let instance = player(&app, entity);
    assert_eq!(
        instance.machine_segments(literal).unwrap().current_state(),
        Some("idle")
    );
    assert_eq!(
        instance
            .machine_segments(&["Combat", "Melee"])
            .unwrap()
            .current_state(),
        None
    );
}

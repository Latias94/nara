use super::*;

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

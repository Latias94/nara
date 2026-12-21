use super::*;

#[test]
fn root_motion_rejects_partial_tracks_and_angle_aliases_before_writing_pose() {
    for (path, value) in [
        ("translation.z", Value::F32(5.0)),
        ("rotation.x", Value::F32(0.5)),
        ("rotation_z", Value::F32(0.5)),
        ("rotation_euler", Value::Vec3(Vec3::ONE)),
    ] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let clip = once(world, 100, [track::<Transform>(None, path, [(0, value)])]);
        let handle = graph(world, clip, []);
        let rest = Transform::from_xyz(5.0, 6.0, 7.0).with_rotation(Quat::from_rotation_y(0.3));
        let entity = world
            .spawn((
                rest,
                AnimationGraphPlayer::new(handle),
                RootMotion3d::default(),
            ))
            .id();
        app.step_fixed(ms(25)).unwrap();
        let error = player(&app, entity).error();
        if path.contains('.') {
            assert!(
                matches!(error, Some(AnimationGraphError::PartialRootTrack)),
                "{error:?}"
            );
        } else {
            assert!(
                matches!(error, Some(AnimationGraphError::UnsupportedRootRotationTrack(field)) if field == &path.parse().unwrap()),
                "{error:?}"
            );
        }
        assert_eq!(pose(&app, entity), rest);
        assert_eq!(
            app.world().get::<RootMotion3d>(entity).unwrap().delta(),
            RootMotionDelta::IDENTITY
        );
    }
}

#[test]
fn designated_root_extracts_looped_translation_and_rotation_while_scale_animates() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let root_id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let locked_pose = Transform {
        translation: Vec3::splat(20.0),
        rotation: Quat::from_rotation_z(0.4),
        ..Transform::IDENTITY
    };
    let root = world.spawn(locked_pose).id();
    let start = Vec3::new(3.0, 1.0, -5.0);
    let tracks = [
        translation(Some(root_id), [(0, start), (100, start + 2.0 * Vec3::Z)]),
        rotation(
            Some(root_id),
            [(0, Quat::IDENTITY), (100, Quat::from_rotation_y(FRAC_PI_2))],
        ),
        track::<Transform>(Some(root_id), "scale", [(0, Value::Vec3(Vec3::splat(1.5)))]),
        translation(None, [(0, Vec3::Y)]),
    ];
    let clip = add_asset(world, clip(100, Loop, tracks, &[])).unwrap();
    let graph = graph(world, ClipNode::new(clip).into(), []);
    let owner = world
        .spawn((
            Transform::IDENTITY,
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
            Transform {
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
            Transform::IDENTITY,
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
            Transform::from_translation(Vec3::Z * 5.0),
            AnimationGraphPlayer::new(graph),
            RootMotion3d::default().with_mode(RootMotionMode::PlanarXZAndYaw),
        ))
        .id();
    for _ in 0..2 {
        app.step_fixed(ms(50)).unwrap();
        let world = app.world_mut().unwrap();
        let motion = world.get_mut::<RootMotion3d>(owner).unwrap().take_delta();
        world.get_mut::<Transform>(owner).unwrap().translation += motion.translation;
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
            Transform {
                rotation: yaw,
                ..Transform::IDENTITY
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
            Transform {
                rotation: yaw,
                ..Transform::IDENTITY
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
            Transform::IDENTITY,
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
    assert_eq!(pose(&app, owner), Transform::IDENTITY);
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
                Transform::IDENTITY,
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
                Transform::IDENTITY,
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
    let joint = world.spawn(Transform::IDENTITY).id();
    let owner = world
        .spawn((
            Transform::IDENTITY,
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
                Transform::IDENTITY,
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
            Transform::IDENTITY,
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
            Transform::IDENTITY,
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
            Transform::IDENTITY,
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
    assert_eq!(pose(&app, owner), Transform::IDENTITY);
}

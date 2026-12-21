use super::*;
use nara_scene::spatial::RenderOrder2d;

#[test]
fn a_state_cut_restores_native_rotation_and_order_before_writing_held_axes() {
    for keep_x in [false, true] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let rest = -Quat::from_rotation_x(0.6);
        let rest_order = RenderOrder2d {
            sub_order: 2.0,
            ..Default::default()
        };
        let animated = once(
            world,
            100,
            [
                track::<Transform>(None, "rotation_z", [(0, Value::F32(2.0))]),
                track::<RenderOrder2d>(None, "sort_group", [(0, Value::I64(5))]),
                track::<RenderOrder2d>(None, "y_sort_offset", [(0, Value::F32(3.0))]),
            ],
        );
        let mut tracks = vec![translation(None, [(0, Vec3::Y)])];
        if keep_x {
            tracks.push(track::<Transform>(
                None,
                "rotation.x",
                [(0, Value::F32(0.25))],
            ));
        }
        let released = once(world, 100, tracks);
        let handle = graph(
            world,
            machine([("animated", animated), ("released", released)], vec![]),
            [],
        );
        let owner = world
            .spawn((
                Transform::from_rotation(rest),
                rest_order,
                AnimationGraphPlayer::new(handle),
            ))
            .id();
        app.step_fixed(ms(20)).unwrap();
        assert_eq!(pose(&app, owner).rotation, Quat::from_rotation_z(2.0));
        assert_eq!(
            app.world().get::<RenderOrder2d>(owner).unwrap().sort_group,
            Some(5)
        );
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationGraphPlayer>(owner)
            .unwrap()
            .travel_state("root", "released")
            .unwrap();
        app.step_fixed(ms(20)).unwrap();
        assert_state(&app, owner, "released", 20);
        let mut expected = rest.to_array();
        if keep_x {
            expected[0] = 0.25;
        }
        assert_eq!(
            pose(&app, owner),
            Transform::from_translation(Vec3::Y).with_rotation(Quat::from_array(expected))
        );
        assert_eq!(app.world().get::<RenderOrder2d>(owner), Some(&rest_order));
    }
}

#[test]
fn play_restart_and_rebinding_keep_previous_ownership_until_restoration() {
    for action in ["play", "restart", "rebind"] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        let idle = once(world, 100, [translation(None, [(0, Vec3::X)])]);
        let replacement = graph(world, idle.clone(), []);
        let animated = once(
            world,
            100,
            [
                track::<Transform>(Some(id), "rotation_euler", [(0, Value::Vec3(Vec3::Y))]),
                track::<RenderOrder2d>(Some(id), "sort_group", [(0, Value::I64(6))]),
            ],
        );
        let handle = graph(
            world,
            machine([("idle", idle), ("animated", animated)], vec![]),
            [],
        );
        let rest = Transform::from_rotation(Quat::from_rotation_x(0.4));
        let rest_order = RenderOrder2d::default();
        let a = world.spawn((rest, rest_order)).id();
        let b = world.spawn((Transform::IDENTITY, rest_order)).id();
        let mut player_state = AnimationGraphPlayer::new(handle);
        player_state.travel_state("root", "animated").unwrap();
        let owner = world
            .spawn((
                Transform::IDENTITY,
                AnimationTargetEntities::new([(id, a)].into()),
                player_state,
            ))
            .id();
        app.step_fixed(ms(20)).unwrap();
        assert_eq!(pose(&app, a).rotation, Quat::from_rotation_y(1.0));
        assert_eq!(
            app.world().get::<RenderOrder2d>(a).unwrap().sort_group,
            Some(6)
        );
        let mut entity = app.world_mut().unwrap().entity_mut(owner);
        match action {
            "play" => entity
                .get_mut::<AnimationGraphPlayer>()
                .unwrap()
                .play(replacement),
            "restart" => entity.get_mut::<AnimationGraphPlayer>().unwrap().restart(),
            "rebind" => {
                entity.insert(AnimationTargetEntities::new([(id, b)].into()));
            }
            _ => unreachable!(),
        }
        app.step_fixed(ms(20)).unwrap();
        assert!(player(&app, owner).error().is_none(), "{action}");
        assert_eq!(pose(&app, a), rest, "{action}");
        assert_eq!(
            app.world().get::<RenderOrder2d>(a),
            Some(&rest_order),
            "{action}"
        );
        if action == "rebind" {
            assert_rotation(pose(&app, b).rotation, Quat::from_rotation_y(1.0));
            assert_eq!(
                app.world().get::<RenderOrder2d>(b).unwrap().sort_group,
                Some(6)
            );
        }
    }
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
fn additive_layer_offsets_mapped_upper_body_from_the_authored_start_and_excludes_legs() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let chest_id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let legs_id = "00000000-0000-4000-8000-000000000002".parse().unwrap();
    let chest = world.spawn(Transform::IDENTITY).id();
    let legs = world.spawn(Transform::IDENTITY).id();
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
        [spine, head, leg].map(|id| (id, world.spawn(Transform::from_translation(Vec3::Y)).id()));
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
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(graph)))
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
        let rest = Transform {
            translation: 2.0 * Vec3::Y,
            rotation: Quat::from_rotation_y(0.4),
            ..Transform::IDENTITY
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
                Transform::IDENTITY,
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
        [track::<Transform>(
            None,
            "translation",
            [(0, Value::Vec3(Vec3::new(10.0, 20.0, 0.0)))],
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
        [track::<Transform>(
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
            Transform::from_xy(2.0, 3.0),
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
        let actual = app.world().get::<Transform>(entity).unwrap().translation;
        assert_eq!(
            actual,
            Vec3::new(x, if base == 0.0 { 20.0 } else { 3.0 }, 0.0)
        );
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
            Transform::COMPONENT_ID,
            |_, entity, path, value| {
                let Value::F32(value) = *value else {
                    return Err(PropertyAnimationError::WrongValue(path.clone()));
                };
                Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
                    world.get_mut::<Transform>(entity).unwrap().translation.x = value;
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
            [track::<Transform>(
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
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    app.step_fixed(ms(100)).unwrap();
    assert!(player(&app, entity).error().is_none());
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().translation.x,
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
        Transform::COMPONENT_ID,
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
            [track::<Transform>(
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
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();

    app.step_fixed(ms(100)).unwrap();
    assert!(
        matches!(player(&app, entity).error(), Some(AnimationGraphError::Property(PropertyAnimationError::WrongValue(path))) if path.to_string() == "translation.x")
    );
    assert_eq!(pose(&app, entity), Transform::IDENTITY);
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
            [track::<Transform>(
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
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(graph)))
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
        [track::<Transform>(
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
            Transform {
                scale: Vec3::new(2.0, -3.0, 1.0),
                ..Transform::IDENTITY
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
                Transform::IDENTITY,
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

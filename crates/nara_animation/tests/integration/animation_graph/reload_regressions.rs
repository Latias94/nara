use nara_asset::Assets;
use nara_ecs::Component;

use super::*;
use nara_animation::{Easing, PreparedPropertyWrite, PropertyKeyframe};
use nara_reflect::ComponentTypeId;

fn reload(app: &mut App, handle: Handle<AnimationGraph>, graph: AnimationGraph) {
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<AnimationGraph>>()
        .insert(handle, graph);
}

#[test]
fn released_angle_and_optional_order_restore_native_values_after_reload() {
    use nara_scene::spatial::RenderOrder2d;

    for blend in [0, 100] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let angle = 5.0 * PI;
        let old = once(
            world,
            1000,
            [
                track::<Transform>(None, "rotation_z", [(0, Value::F32(angle))]),
                track::<Transform>(None, "translation.y", [(0, Value::F32(30.0))]),
                track::<RenderOrder2d>(None, "sort_group", [(0, Value::I64(7))]),
                track::<RenderOrder2d>(None, "y_sort_offset", [(0, Value::F32(13.0))]),
            ],
        );
        let new = once(
            world,
            1000,
            [track::<Transform>(
                None,
                "translation.x",
                [(0, Value::F32(20.0))],
            )],
        );
        let handle = graph(world, old, []);
        let replacement = AnimationGraph::new(new, []).unwrap();
        let mut graph_player = AnimationGraphPlayer::new(handle);
        // The display clock owns smoothed ECS writes.
        graph_player.clock = SimClock::Virtual;
        graph_player.set_hot_reload_blend_duration(ms(blend));
        let rest = Transform::from_xyz(2.0, 3.0, 4.0)
            .with_rotation(Quat::from_xyzw(0.25, -0.5, 0.125, -1.0));
        let order = RenderOrder2d {
            layer: -4,
            sub_order: 1.5,
            ..Default::default()
        };
        let entity = world.spawn((rest, order, graph_player)).id();
        app.update_with_delta(ms(10)).unwrap();
        assert_eq!(pose(&app, entity).rotation, Quat::from_rotation_z(angle));
        assert_eq!(
            app.world().get::<RenderOrder2d>(entity).unwrap().sort_group,
            Some(7)
        );
        reload(&mut app, handle, replacement);
        app.update_with_delta(ms(10)).unwrap();
        if blend > 0 {
            assert_eq!(pose(&app, entity).rotation, Quat::from_rotation_z(angle));
            app.update_with_delta(ms(blend)).unwrap();
        }
        assert!(
            player(&app, entity).error().is_none(),
            "{:?}",
            player(&app, entity).error()
        );
        assert_eq!(
            pose(&app, entity),
            Transform {
                translation: Vec3::new(20.0, 3.0, 4.0),
                ..rest
            }
        );
        assert_eq!(app.world().get::<RenderOrder2d>(entity), Some(&order));
    }
}

#[test]
fn retired_antipodal_quaternion_preserves_the_rest_orientation_throughout_the_blend() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let rest = Quat::from_rotation_y(1.1) * Quat::from_rotation_x(0.65);
    let old = once(world, 1000, [rotation(None, [(0, -rest)])]);
    let new = once(world, 1000, []);
    let handle = graph(world, old, []);
    let replacement = AnimationGraph::new(new, []).unwrap();
    let mut player = AnimationGraphPlayer::new(handle);
    player.set_hot_reload_blend_duration(ms(100));
    let entity = world
        .spawn((
            Transform {
                rotation: rest,
                ..Transform::IDENTITY
            },
            player,
        ))
        .id();
    app.step_fixed(ms(10)).unwrap();
    assert!(pose(&app, entity).rotation.abs_diff_eq(-rest, EPSILON));

    reload(&mut app, handle, replacement);
    app.step_fixed(ms(10)).unwrap();
    assert_rotation(pose(&app, entity).rotation, rest);
    for _ in 0..10 {
        app.step_fixed(ms(10)).unwrap();
        assert_rotation(pose(&app, entity).rotation, rest);
    }
    assert_eq!(pose(&app, entity).rotation, rest);
}

#[test]
fn new_raw_axis_track_keeps_its_channel_when_the_old_angle_binding_releases() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let rest = Quat::from_xyzw(0.25, -0.5, 0.125, -1.0);
    let old = once(
        world,
        1000,
        [track::<Transform>(
            None,
            "rotation_euler",
            [(0, Value::Vec3(Vec3::ONE))],
        )],
    );
    let new = once(
        world,
        1000,
        [track::<Transform>(
            None,
            "rotation.x",
            [(0, Value::F32(0.75))],
        )],
    );
    let handle = graph(world, old, []);
    let mut graph_player = AnimationGraphPlayer::new(handle);
    graph_player.set_hot_reload_blend_duration(ms(100));
    let entity = world
        .spawn((Transform::from_rotation(rest), graph_player))
        .id();
    app.step_fixed(ms(10)).unwrap();
    reload(&mut app, handle, AnimationGraph::new(new, []).unwrap());
    for delta in [10, 100] {
        app.step_fixed(ms(delta)).unwrap();
        assert!(
            player(&app, entity).error().is_none(),
            "{:?}",
            player(&app, entity).error()
        );
        let [_, y, z, w] = rest.to_array();
        let rotation = pose(&app, entity).rotation;
        assert_eq!([rotation.y, rotation.z, rotation.w], [y, z, w]);
    }
    assert_eq!(pose(&app, entity).rotation.x, 0.75);
}

#[test]
fn active_dead_blend_follows_whole_and_axis_layout_changes_in_both_directions() {
    for axis_first in [false, true] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let movement = |axis, x| {
            if axis {
                track::<Transform>(None, "translation.x", [(0, Value::F32(x))])
            } else {
                translation(None, [(0, x * Vec3::X)])
            }
        };
        let previous = once(world, 1000, [movement(!axis_first, 10.0)]);
        let first = once(world, 1000, [movement(axis_first, 30.0)]);
        let second = once(world, 1000, [movement(!axis_first, 40.0)]);
        let replacement = AnimationGraph::new(
            machine(
                [("first", first), ("second", second)],
                vec![StateTransition {
                    exit_time: Some(0.025),
                    ..transition(0, 1)
                }],
            ),
            [],
        )
        .unwrap();
        let handle = graph(world, previous, []);
        let mut graph_player = AnimationGraphPlayer::new(handle);
        // The display clock owns smoothed ECS writes.
        graph_player.clock = SimClock::Virtual;
        graph_player.set_hot_reload_blend_duration(ms(100));
        let entity = world.spawn((Transform::IDENTITY, graph_player)).id();
        app.update_with_delta(ms(10)).unwrap();
        reload(&mut app, handle, replacement);
        app.update_with_delta(ms(10)).unwrap();
        assert_eq!(pose(&app, entity).translation.x, 10.0);
        app.update_with_delta(ms(50)).unwrap();
        assert_eq!(player(&app, entity).current_state(), Some("second"));
        assert_eq!(
            pose(&app, entity).translation.x,
            25.0,
            "axis_first = {axis_first}"
        );
        app.update_with_delta(ms(50)).unwrap();
        assert_eq!(pose(&app, entity).translation.x, 40.0);
    }
}

#[test]
fn moving_reload_destination_with_matching_velocity_never_overshoots() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let movement = |x| translation(None, [(0, x * Vec3::X), (1000, (x + 100.0) * Vec3::X)]);
    let old = once(world, 1000, [movement(10.0)]);
    let new = once(world, 1000, [movement(11.0)]);
    let handle = graph(world, old, []);
    let mut player = AnimationGraphPlayer::new(handle);
    player.set_hot_reload_blend_duration(ms(100));
    let entity = world.spawn((Transform::IDENTITY, player)).id();
    app.step_fixed(ms(10)).unwrap();
    app.step_fixed(ms(10)).unwrap();
    reload(&mut app, handle, AnimationGraph::new(new, []).unwrap());
    app.step_fixed(ms(10)).unwrap();
    for offset in 0..=10 {
        assert!((pose(&app, entity).translation.x - (12.0 + offset as f32)).abs() < EPSILON);
        app.step_fixed(ms(10)).unwrap();
    }
}

#[test]
fn moving_rotation_remains_continuous_crossing_a_half_turn_during_reload() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let old = once(world, 1000, [rotation(None, [(0, Quat::IDENTITY)])]);
    let before_half_turn = Quat::from_rotation_y(179.0_f32.to_radians());
    let after_half_turn = Quat::from_rotation_y(181.0_f32.to_radians());
    let new = once(
        world,
        1000,
        [rotation(
            None,
            [
                (0, before_half_turn),
                (50, before_half_turn),
                (60, after_half_turn),
            ],
        )],
    );
    let handle = graph(world, old, []);
    let mut graph_player = AnimationGraphPlayer::new(handle);
    // The display clock owns smoothed ECS writes.
    graph_player.clock = SimClock::Virtual;
    graph_player.set_hot_reload_blend_duration(ms(100));
    let entity = world.spawn((Transform::IDENTITY, graph_player)).id();
    app.update_with_delta(ms(10)).unwrap();
    reload(&mut app, handle, AnimationGraph::new(new, []).unwrap());

    let mut previous = Quat::IDENTITY;
    for tick in 0..=10 {
        app.update_with_delta(ms(10)).unwrap();
        let current = pose(&app, entity).rotation;
        assert!(current.is_normalized());
        let delta = (2.0 * previous.dot(current).abs().min(1.0).acos()).to_degrees();
        assert!(delta < 32.0, "tick {tick} jumped by {delta} degrees");
        assert!(player(&app, entity).error().is_none());
        previous = current;
    }
    assert_rotation(previous, after_half_turn);
}

#[test]
fn switching_from_a_root_axis_track_to_full_root_motion_preserves_controller_translation() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let moving = translation(None, [(0, Vec3::ZERO), (1000, 100.0 * Vec3::X)]);
    let old = once(
        world,
        1000,
        [track::<Transform>(
            None,
            "translation.x",
            [(0, Value::F32(0.0)), (1000, Value::F32(100.0))],
        )],
    );
    let new = once(world, 1000, [moving]);
    let handle = graph(world, old, []);
    let entity = world
        .spawn((Transform::IDENTITY, AnimationGraphPlayer::new(handle)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(entity).insert(RootMotion3d::new(None));
    world.get_mut::<Transform>(entity).unwrap().translation.x = 21.0;
    reload(&mut app, handle, AnimationGraph::new(new, []).unwrap());
    for tick in 0..=16 {
        app.step_fixed(ms(10)).unwrap();
        assert!((pose(&app, entity).translation.x - (21.0 + tick as f32)).abs() < EPSILON);
        let world = app.world_mut().unwrap();
        let delta = world.get_mut::<RootMotion3d>(entity).unwrap().take_delta();
        assert!(delta.translation.abs_diff_eq(Vec3::X, EPSILON));
        world.get_mut::<Transform>(entity).unwrap().translation += delta.translation;
    }
}

#[derive(Component)]
struct WriteOnly(f32);
const WRITE_ONLY: &str = "test.WriteOnly";

fn register_write_only(world: &mut World) {
    world.resource_mut::<PropertyAppliers>().register_prepared(
        WRITE_ONLY,
        |world, entity, path, value| {
            let Value::F32(value) = *value else {
                return Err(PropertyAnimationError::WrongValue(path.clone()));
            };
            let before = world
                .get::<WriteOnly>(entity)
                .ok_or(PropertyAnimationError::MissingComponent(WRITE_ONLY))?
                .0;
            Ok(PreparedPropertyWrite::reversible(
                move |world| {
                    let Some(mut field) = world.get_mut::<WriteOnly>(entity) else {
                        return false;
                    };
                    field.0 = value;
                    true
                },
                move |world| {
                    if let Some(mut field) = world.get_mut::<WriteOnly>(entity) {
                        field.0 = before;
                    }
                },
            ))
        },
        |_, _, _| Ok(true),
    );
}

fn write_only_track(keys: impl IntoIterator<Item = (u64, f32)>) -> PropertyTrack {
    PropertyTrack::new(
        None,
        ComponentTypeId::new(WRITE_ONLY),
        "value".parse().unwrap(),
        keys.into_iter()
            .map(|(time, value)| PropertyKeyframe::new(ms(time), Value::F32(value), Easing::Linear))
            .collect(),
    )
    .unwrap()
}

#[test]
fn retiring_a_live_write_only_property_rejects_the_candidate_without_a_rest_reader() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    register_write_only(world);
    let old_track = write_only_track([(0, 0.0), (1000, 100.0)]);
    let old = once(world, 1000, [old_track]);
    let new = once(world, 1000, []);
    let handle = graph(world, old, []);
    let entity = world
        .spawn((WriteOnly(7.0), AnimationGraphPlayer::new(handle)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(app.world().get::<WriteOnly>(entity).unwrap().0, 1.0);
    reload(&mut app, handle, AnimationGraph::new(new, []).unwrap());
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(app.world().get::<WriteOnly>(entity).unwrap().0, 2.0);
    assert!(
        matches!(player(&app, entity).error(), Some(AnimationGraphError::MissingRestPose { component, .. }) if component.as_str() == WRITE_ONLY)
    );
}

#[test]
fn an_active_dead_blend_finishes_when_a_state_stops_writing_a_write_only_property() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    register_write_only(world);
    let old = once(world, 1000, [write_only_track([(0, 10.0)])]);
    let first = once(world, 1000, [write_only_track([(0, 30.0)])]);
    let second = once(world, 1000, []);
    let replacement = AnimationGraph::new(
        machine(
            [("first", first), ("second", second)],
            vec![StateTransition {
                conditions: vec![AnimCondition::Trigger {
                    parameter: "leave".into(),
                }],
                ..transition(0, 1)
            }],
        ),
        [AnimParameter::new("leave", AnimParam::Trigger)],
    )
    .unwrap();
    let handle = graph(world, old, []);
    let mut graph_player = AnimationGraphPlayer::new(handle);
    // The display clock owns smoothed ECS writes.
    graph_player.clock = SimClock::Virtual;
    graph_player.set_hot_reload_blend_duration(ms(100));
    let entity = world.spawn((WriteOnly(7.0), graph_player)).id();
    app.update_with_delta(ms(10)).unwrap();
    reload(&mut app, handle, replacement);
    app.update_with_delta(ms(10)).unwrap();
    assert_state(&app, entity, "first", 10);
    let value = |app: &App| app.world().get::<WriteOnly>(entity).unwrap().0;
    assert_eq!(value(&app), 10.0);

    set_parameter(&mut app, entity, "leave", AnimParam::Trigger);
    app.update_with_delta(ms(50)).unwrap();
    assert_state(&app, entity, "second", 50);
    assert_eq!(value(&app), 20.0);
    app.update_with_delta(ms(50)).unwrap();
    assert_state(&app, entity, "second", 100);
    assert_eq!(value(&app), 30.0);
    app.update_with_delta(ms(10)).unwrap();
    assert_state(&app, entity, "second", 110);
}

fn event_machine(states: Vec<AnimationState>, transitions: Vec<StateTransition>) -> AnimationNode {
    AnimationNode::StateMachine(StateMachineNode {
        states,
        transitions,
        initial: 0,
        aliases: vec![],
    })
}

fn event_names(app: &mut App) -> Vec<String> {
    state_events(app)
        .into_iter()
        .map(|event| event.name)
        .collect()
}

#[test]
fn hard_cut_exits_active_nested_machines_before_entering_the_destination() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = once(world, 1000, []);
    let nested = event_machine(vec![event_state("inner", clip.clone())], vec![]);
    let root = event_machine(
        vec![event_state("outer", nested), event_state("next", clip)],
        vec![StateTransition {
            conditions: vec![AnimCondition::Trigger {
                parameter: "cut".into(),
            }],
            ..transition(0, 1)
        }],
    );
    let handle = graph(world, root, [AnimParameter::new("cut", AnimParam::Trigger)]);
    let entity = world.spawn(AnimationGraphPlayer::new(handle)).id();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(event_names(&mut app), ["outer-enter", "inner-enter"]);
    set_parameter(&mut app, entity, "cut", AnimParam::Trigger);
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(
        event_names(&mut app),
        ["inner-exit", "outer-exit", "next-enter"]
    );
    app.step_fixed(ms(10)).unwrap();
    assert!(event_names(&mut app).is_empty());
}

#[test]
fn removing_an_overlay_on_reload_exits_its_nested_states_and_keeps_the_base_state() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = once(world, 1000, []);
    let base = event_machine(vec![event_state("base", clip.clone())], vec![]);
    let inner = event_machine(vec![event_state("inner", clip)], vec![]);
    let overlay = event_machine(vec![event_state("overlay", inner)], vec![]);
    let root = AnimationNode::AddLayer(AddLayerNode {
        base: Box::new(base.clone()),
        layer: Box::new(overlay),
        mode: LayerMode::Override,
        mask: None,
        weight: LayerWeight::Constant(1.0),
    });
    let handle = graph(world, root, []);
    world.spawn(AnimationGraphPlayer::new(handle));
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(
        event_names(&mut app),
        ["base-enter", "overlay-enter", "inner-enter"]
    );
    reload(&mut app, handle, AnimationGraph::new(base, []).unwrap());
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(event_names(&mut app), ["inner-exit", "overlay-exit"]);
    app.step_fixed(ms(10)).unwrap();
    assert!(event_names(&mut app).is_empty());
}

#[test]
fn explicitly_removing_the_graph_pauses_the_committed_pose_and_clock_until_reinsertion() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let old = once(
        world,
        1000,
        [translation(
            None,
            [(0, Vec3::ZERO), (1000, 100.0 * Vec3::X)],
        )],
    );
    let handle = graph(world, machine([("run", old)], vec![]), []);
    let mut graph_player = AnimationGraphPlayer::new(handle);
    graph_player.set_hot_reload_blend_duration(Duration::ZERO);
    let entity = world.spawn((Transform::IDENTITY, graph_player)).id();
    app.step_fixed(ms(20)).unwrap();
    let removed = app
        .world_mut()
        .unwrap()
        .resource_mut::<Assets<AnimationGraph>>()
        .remove(handle)
        .unwrap();
    let before = pose(&app, entity);
    for _ in 0..3 {
        app.step_fixed(ms(30)).unwrap();
        assert_eq!(pose(&app, entity), before);
        assert_state(&app, entity, "run", 20);
    }
    reload(&mut app, handle, removed);
    app.step_fixed(ms(30)).unwrap();
    assert_eq!(pose(&app, entity).translation.x, 3.0);
    assert_state(&app, entity, "run", 30);
}

#[test]
fn code_first_graph_depth_accepts_32_nodes_and_rejects_33() {
    const MAX_DEPTH: usize = 32;

    let mut app = app();
    let mut root = once(app.world_mut().unwrap(), 1000, []);
    let wrap = |child| {
        AnimationNode::Blend1D(Blend1DNode {
            parameter: "x".into(),
            samples: vec![(0.0, child)],
            time_sync: BlendTimeSync::Independent,
        })
    };
    for _ in 1..MAX_DEPTH {
        root = wrap(root);
    }
    let parameters = || [AnimParameter::new("x", AnimParam::Float(0.0))];
    assert!(AnimationGraph::new(root.clone(), parameters()).is_ok());
    assert!(matches!(
        AnimationGraph::new(wrap(root), parameters()),
        Err(AnimationGraphError::InvalidGraph(_))
    ));
}

#[test]
fn camera_native_none_restores_on_cut_reload_and_graph_removal_without_registry() {
    use nara_scene::components::CameraSource;
    for action in ["cut", "reload", "remove", "invalid"] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        assert!(!world.contains_resource::<nara_scene::SceneRegistry>());
        let animated = once(
            world,
            1000,
            [
                track::<CameraSource>(None, "orthographic_height", [(0, Value::F32(6.))]),
                track::<CameraSource>(None, "exposure", [(0, Value::F32(1.))]),
            ],
        );
        let released = once(world, 1000, []);
        let handle = graph(
            world,
            machine(
                [("active", animated), ("released", released.clone())],
                vec![],
            ),
            [],
        );
        let e = world
            .spawn((CameraSource::pbr_3d(), AnimationGraphPlayer::new(handle)))
            .id();
        let before = app.capture_fixed_timeline().unwrap();
        app.step_fixed(ms(10)).unwrap();
        let camera = |app: &App| *app.world().get::<CameraSource>(e).unwrap();
        assert_eq!(
            camera(&app).orthographic_height,
            Some(6.),
            "{:?}",
            player(&app, e).error()
        );
        assert_eq!(camera(&app).exposure, 1.);
        match action {
            "remove" => {
                app.world_mut()
                    .unwrap()
                    .entity_mut(e)
                    .remove::<AnimationGraphPlayer>();
            }
            "reload" => reload(&mut app, handle, AnimationGraph::new(released, []).unwrap()),
            "invalid" => app
                .world_mut()
                .unwrap()
                .get_mut::<AnimationGraphPlayer>(e)
                .unwrap()
                .cross_fade_state("root", "released", ms(100))
                .unwrap(),
            _ => app
                .world_mut()
                .unwrap()
                .get_mut::<AnimationGraphPlayer>(e)
                .unwrap()
                .travel_state("root", "released")
                .unwrap(),
        }
        app.step_fixed(ms(10)).unwrap();
        if action == "invalid" {
            assert!(
                matches!(
                    player(&app, e).error(),
                    Some(AnimationGraphError::MissingRestPose { .. })
                ),
                "{:?}",
                player(&app, e).error()
            );
            assert_eq!(camera(&app).orthographic_height, Some(6.));
            assert_eq!(camera(&app).exposure, 1.);
            app.restore_fixed_timeline(&before).unwrap();
            assert_eq!(camera(&app).orthographic_height, None);
            continue;
        }
        assert_eq!(camera(&app).orthographic_height, None, "{action}");
        if action != "remove" {
            app.step_fixed(ms(200)).unwrap();
            assert_eq!(camera(&app).exposure, 0.);
        }
    }
}

#[cfg(feature = "authoring")]
#[test]
fn shared_camera_clip_requires_matching_original_instance_columns() {
    use nara_scene_data::authoring::{RawRon, SceneComponent, SceneEntity, UnknownComponent};
    let uuid = EntityUuid::try_from_uuid(uuid::Uuid::from_u128(39)).unwrap();
    let instance = |name: &str| {
        let mut row = SceneEntity::new(uuid, "camera");
        let id = ComponentTypeId::new(name);
        row.components.insert(
            id.clone(),
            SceneComponent::Unknown(UnknownComponent {
                type_id: id,
                version: nara_reflect::ComponentSchemaVersion::ONE,
                raw: RawRon::from_ron("()").unwrap(),
            }),
        );
        row
    };
    let flat = instance("nara.Camera2dSource");
    let pbr = instance("nara.Camera3dSource");
    for target in [None, Some(uuid)] {
        let track = PropertyTrack::new(
            target,
            ComponentTypeId::new("nara.Camera2dSource"),
            "active".parse().unwrap(),
            vec![PropertyKeyframe::new(
                ms(0),
                Value::Bool(true),
                Easing::Linear,
            )],
        )
        .unwrap();
        let clip = clip(100, Once, [track], &[]);
        assert!(clip.migrate_camera_tracks().is_err());
        assert!(
            clip.migrate_camera_tracks_with_bindings(|_| vec![&flat, &pbr])
                .is_err()
        );
        let migrated = clip
            .migrate_camera_tracks_with_bindings(|id| {
                assert_eq!(id, target);
                vec![&flat]
            })
            .unwrap();
        assert_eq!(migrated.tracks()[0].path.to_string(), "enabled");
        assert_eq!(clip.tracks()[0].path.to_string(), "active");
    }
}

#[test]
fn deep_code_first_input_drains_iteratively_and_nested_group_is_rejected() {
    let mut app = app();
    let mut node = once(app.world_mut().unwrap(), 1000, []);
    let parameters = || [AnimParameter::new("x", AnimParam::Float(0.0))];
    for depth in 1..=100_000 {
        node = AnimationNode::Blend1D(Blend1DNode {
            parameter: "x".into(),
            samples: vec![(0., node)],
            time_sync: BlendTimeSync::Independent,
        });
        if depth == 2 {
            assert!(matches!(
                AnimationGraph::new(node.clone(), parameters())
                    .unwrap()
                    .with_root_sync_group("g", nara_animation::graph::SyncGroupRole::Auto),
                Err(AnimationGraphError::InvalidSyncGroup(_))
            ));
        }
    }
    assert!(matches!(
        AnimationGraph::new(node, parameters()),
        Err(AnimationGraphError::InvalidGraph(_))
    ));
}

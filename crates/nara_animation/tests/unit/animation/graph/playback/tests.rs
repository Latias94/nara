use nara_core::Vec3;

use super::super::{
    AddLayerNode, AnimParam, AnimParameter, AnimationGraphError, AnimationGraphPlayer,
    AnimationNode, LayerMode, LayerWeight,
    fixtures::{app, graph, ms, once, player, pose, set_parameter, translation},
};
use crate::{AnimationTargetEntities, PropertyAnimationError};
use nara_scene::spatial::Transform;

#[test]
fn despawned_bindings_are_compacted_without_recapturing_live_rest() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let transient_id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let stable_id = "00000000-0000-4000-8000-000000000002".parse().unwrap();
    let stable_rest = 8.0 * Vec3::Y;
    let stable = world.spawn(Transform::from_translation(stable_rest)).id();
    let mut transient = world.spawn(Transform::IDENTITY).id();
    let targets = |transient| {
        AnimationTargetEntities::new([(transient_id, transient), (stable_id, stable)].into())
    };
    let base = once(world, 100, []);
    let overlay = once(
        world,
        100,
        [
            translation(Some(transient_id), [(0, 10.0 * Vec3::X)]),
            translation(Some(stable_id), [(0, 20.0 * Vec3::X)]),
        ],
    );
    let graph = graph(
        world,
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(overlay),
            mask: None,
            mode: LayerMode::Override,
            weight: LayerWeight::Parameter("overlay".into()),
        }),
        [AnimParameter::new("overlay", AnimParam::Float(0.5))],
    );
    let owner = world
        .spawn((AnimationGraphPlayer::new(graph), targets(transient)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    let stable_overlay = Vec3::new(10.0, 4.0, 0.0);
    assert_eq!(pose(&app, stable).translation, stable_overlay);
    assert_eq!(pose(&app, transient).translation, 5.0 * Vec3::X);

    for height in [2.0, 4.0, 6.0] {
        assert!(app.world_mut().unwrap().despawn(transient));
        app.step_fixed(ms(10)).unwrap();
        let state = player(&app, owner);
        assert!(
            matches!(state.error(), Some(AnimationGraphError::Property(PropertyAnimationError::MissingTarget(id))) if *id == transient_id)
        );
        assert_eq!(state.held_fields, [0]);

        set_parameter(&mut app, owner, "overlay", AnimParam::Float(0.0));
        app.step_fixed(ms(10)).unwrap();
        assert!(player(&app, owner).error().is_none());
        assert_eq!(pose(&app, stable).translation, stable_rest);

        let world = app.world_mut().unwrap();
        transient = world
            .spawn(Transform::from_translation(height * Vec3::Y))
            .id();
        world.entity_mut(owner).insert(targets(transient));
        set_parameter(&mut app, owner, "overlay", AnimParam::Float(0.5));
        app.step_fixed(ms(10)).unwrap();
        let state = player(&app, owner);
        assert!(state.error().is_none());
        let mut held_fields = state.held_fields.clone();
        held_fields.sort_unstable();
        assert_eq!(held_fields, [0, 1]);
        assert_eq!(
            pose(&app, transient).translation,
            Vec3::new(5.0, height * 0.5, 0.0)
        );
        assert_eq!(pose(&app, stable).translation, stable_overlay);
    }

    let world = app.world_mut().unwrap();
    world
        .get_mut::<AnimationGraphPlayer>(owner)
        .unwrap()
        .pause();
    assert!(world.despawn(transient));
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(player(&app, owner).held_fields, [0]);
    assert_eq!(pose(&app, stable).translation, stable_overlay);
}

#[test]
fn blend_space_face_and_hull_hints_follow_each_players_queries() {
    use super::super::Blend2DNode;
    use super::{Node, NodeState};
    use nara_core::Vec2;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = once(world, 100, []);
    let handle = graph(
        world,
        AnimationNode::Blend2D(Blend2DNode {
            x_parameter: "x".into(),
            y_parameter: "y".into(),
            samples: [Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ONE]
                .into_iter()
                .map(|point| (point, clip.clone()))
                .collect(),
            time_sync: super::super::BlendTimeSync::Independent,
        }),
        [
            AnimParameter::new("x", AnimParam::Float(0.15)),
            AnimParameter::new("y", AnimParam::Float(0.25)),
        ],
    );
    let a = world.spawn(AnimationGraphPlayer::new(handle)).id();
    let b = world.spawn(AnimationGraphPlayer::new(handle)).id();
    let set = |app: &mut _, entity, point: Vec2| {
        set_parameter(app, entity, "x", AnimParam::Float(point.x));
        set_parameter(app, entity, "y", AnimParam::Float(point.y));
    };
    let hints = |app: &_, entity| {
        let runtime = player(app, entity).runtime.as_ref().unwrap();
        let root = runtime.asset.graph.0.root();
        let NodeState::Blend2D {
            face: Some(index),
            hull_edge,
            ..
        } = runtime.nodes[root]
        else {
            panic!("Blend2D should retain its last interior face");
        };
        let Node::Blend2D { space, .. } = &runtime.asset.graph.0.nodes[root].kind else {
            unreachable!()
        };
        let super::super::blend_space::Topology::Triangulated {
            triangles,
            hull_edges,
        } = &space.topology
        else {
            unreachable!()
        };
        assert!(index < triangles.len());
        assert!(hull_edge.is_none_or(|edge| edge < hull_edges.len()));
        (index, hull_edge)
    };
    set(&mut app, b, Vec2::new(0.85, 0.75));
    app.step_fixed(ms(10)).unwrap();
    let first = hints(&app, a);
    let second = hints(&app, b);
    assert_ne!(first, second);
    app.step_fixed(ms(10)).unwrap();
    assert_eq!((hints(&app, a), hints(&app, b)), (first, second));
    set(&mut app, a, Vec2::new(0.82, 0.78));
    set(&mut app, b, Vec2::new(0.1, 0.2));
    app.step_fixed(ms(10)).unwrap();
    assert_eq!((hints(&app, a), hints(&app, b)), (second, first));

    let below = Vec2::new(0.25, -1.0);
    let right = Vec2::new(2.0, 0.25);
    set(&mut app, a, below);
    set(&mut app, b, right);
    app.step_fixed(ms(10)).unwrap();
    let a_edge = hints(&app, a).1.unwrap();
    let b_edge = hints(&app, b).1.unwrap();
    assert_ne!(a_edge, b_edge);
    set(&mut app, a, Vec2::new(0.75, -2.0));
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(hints(&app, a), (second.0, Some(a_edge)));
    assert_eq!(hints(&app, b), (first.0, Some(b_edge)));
    set(&mut app, a, right);
    set(&mut app, b, below);
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(hints(&app, a), (second.0, Some(b_edge)));
    assert_eq!(hints(&app, b), (first.0, Some(a_edge)));
}

#[test]
fn releasing_one_track_restores_its_rest_and_keeps_the_live_track_held() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let rest = 7.0 * Vec3::Y;
    let target = world.spawn(Transform::from_translation(rest)).id();
    let base = once(world, 100, [translation(None, [(0, Vec3::X)])]);
    let layer = once(world, 100, [translation(Some(id), [(0, Vec3::Z)])]);
    let handle = graph(
        world,
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(layer),
            mask: None,
            mode: LayerMode::Override,
            weight: LayerWeight::Parameter("weight".into()),
        }),
        [AnimParameter::new("weight", AnimParam::Float(1.0))],
    );
    let owner = world
        .spawn((
            Transform::IDENTITY,
            AnimationGraphPlayer::new(handle),
            AnimationTargetEntities::new([(id, target)].into()),
        ))
        .id();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, target).translation, Vec3::Z);
    assert_eq!(player(&app, owner).held_fields.len(), 2);
    set_parameter(&mut app, owner, "weight", AnimParam::Float(0.0));
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, target).translation, rest);
    assert_eq!(pose(&app, owner).translation, Vec3::X);
    assert_eq!(player(&app, owner).held_fields.len(), 1);
}

#[test]
fn graph_cut_after_rebase_keeps_property_spring_in_local_space() {
    for axis in [true, false] {
        check_rebased_cut(axis);
    }
}

fn check_rebased_cut(axis: bool) {
    use crate::graph::{AnimationState, StateMachineNode, TransitionBlendMode};
    use nara_scene::spatial::{ChildOf, FloatingOrigin3d, SpatialPlugin};
    let mut app = app();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let track = |x| {
        if axis {
            crate::graph::fixtures::track::<Transform>(
                None,
                "translation.x",
                [(0, crate::KeyframeValue::F32(x))],
            )
        } else {
            translation(None, [(0, Vec3::X * x)])
        }
    };
    let first = once(world, 1000, [track(65540.)]);
    let next = once(world, 1000, [track(14.)]);
    let machine = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new("a", first),
            AnimationState::new("b", next),
        ],
        aliases: vec![],
        transitions: vec![],
    });
    let handle = graph(world, machine, []);
    let mut graph_player = AnimationGraphPlayer::new(handle);
    graph_player.clock = nara_app::SimClock::Virtual;
    graph_player
        .set_transition_blend_mode(TransitionBlendMode::Inertialize {
            halflife_secs: 0.12,
        })
        .unwrap();
    let relay = world.spawn_empty().id();
    let root = world
        .spawn((
            graph_player,
            ChildOf(relay),
            Transform::from_xyz(65540., 0., 0.),
        ))
        .id();
    world.spawn((FloatingOrigin3d, Transform::from_xyz(65536., 0., 0.)));
    app.update_with_delta(ms(16)).unwrap();
    assert_eq!(
        app.world().get::<Transform>(root).unwrap().translation.x,
        4.
    );
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(root)
        .unwrap()
        .inertialize_state("root", "b", 0.12)
        .unwrap();
    app.update_with_delta(ms(16)).unwrap();
    let x = app.world().get::<Transform>(root).unwrap().translation.x;
    assert!((4.0..6.0).contains(&x), "first cut sample {x}");
}

#[test]
fn graph_inertializer_recenters_origin_across_thousands_of_rebases() {
    use crate::graph::{AnimationState, StateMachineNode, TransitionBlendMode};
    use nara_scene::spatial::{FloatingOrigin3d, SpatialPlugin};
    let mut app = app();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let first = once(
        world,
        10_000,
        [crate::graph::fixtures::track::<Transform>(
            None,
            "translation.y",
            [(0, crate::KeyframeValue::F32(1.125))],
        )],
    );
    let next = once(
        world,
        10_000,
        [crate::graph::fixtures::track::<Transform>(
            None,
            "translation.y",
            [(0, crate::KeyframeValue::F32(3.125))],
        )],
    );
    let machine = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        states: vec![
            AnimationState::new("a", first),
            AnimationState::new("b", next),
        ],
        aliases: vec![],
        transitions: vec![],
    });
    let handle = graph(world, machine, []);
    let mut graph_player = AnimationGraphPlayer::new(handle);
    graph_player.clock = nara_app::SimClock::Virtual;
    graph_player
        .set_transition_blend_mode(TransitionBlendMode::Inertialize {
            halflife_secs: 0.12,
        })
        .unwrap();
    let root = world
        .spawn((graph_player, Transform::from_xyz(4.125, 1.125, 0.)))
        .id();
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xyz(0., 0., 0.)))
        .id();
    app.update_with_delta(ms(16)).unwrap();
    // Simulate 5,000 floating-origin rebases of 4096m each (> 20,000,000m total travel,
    // well past f32 1.0 ULP threshold at 16,777,216m) at a steady 4 m/s travel pace.
    for _ in 0..5_000 {
        let w = app.world_mut().unwrap();
        w.get_mut::<Transform>(anchor).unwrap().translation.x = 4096.0;
        w.get_mut::<Transform>(root).unwrap().translation.x = 4100.125;
        app.update_with_delta(std::time::Duration::from_secs(1024))
            .unwrap();
        assert_eq!(
            app.world().get::<Transform>(root).unwrap().translation.x,
            4.125
        );
    }
    // Settle for one 16ms stationary frame, then cut translation.y 1.125 -> 3.125.
    app.update_with_delta(ms(16)).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(root)
        .unwrap()
        .inertialize_state("root", "b", 0.12)
        .unwrap();
    app.update_with_delta(ms(16)).unwrap();
    let t = app.world().get::<Transform>(root).unwrap().translation;
    assert_eq!(
        t.x, 4.125,
        "x lost sub-unit precision after 5,000 rebases: {t:?}"
    );
    assert!(
        (1.125..=3.125).contains(&t.y),
        "y cut after 5,000 rebases spiked: {t:?}"
    );
}

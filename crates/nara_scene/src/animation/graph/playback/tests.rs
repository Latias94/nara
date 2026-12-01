use nara_core::Vec3;

use super::super::{
    AddLayerNode, AnimParam, AnimParameter, AnimationGraphError, AnimationGraphPlayer,
    AnimationNode, LayerMode, LayerWeight,
    tests::{app, graph, ms, once, player, pose, set_parameter, translation},
};
use crate::{
    animation::{AnimationTargetEntities, PropertyAnimationError},
    spatial::Transform3d,
};

#[test]
fn despawned_bindings_are_compacted_without_recapturing_live_rest() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let transient_id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let stable_id = "00000000-0000-4000-8000-000000000002".parse().unwrap();
    let stable_rest = 8.0 * Vec3::Y;
    let stable = world.spawn(Transform3d::from_translation(stable_rest)).id();
    let mut transient = world.spawn(Transform3d::IDENTITY).id();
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
        assert_eq!(state.layer_only, [0]);

        set_parameter(&mut app, owner, "overlay", AnimParam::Float(0.0));
        app.step_fixed(ms(10)).unwrap();
        assert!(player(&app, owner).error().is_none());
        assert_eq!(pose(&app, stable).translation, stable_rest);

        let world = app.world_mut().unwrap();
        transient = world
            .spawn(Transform3d::from_translation(height * Vec3::Y))
            .id();
        world.entity_mut(owner).insert(targets(transient));
        set_parameter(&mut app, owner, "overlay", AnimParam::Float(0.5));
        app.step_fixed(ms(10)).unwrap();
        let state = player(&app, owner);
        assert!(state.error().is_none());
        let mut layer_only = state.layer_only.clone();
        layer_only.sort_unstable();
        assert_eq!(layer_only, [0, 1]);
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
    assert_eq!(player(&app, owner).layer_only, [0]);
    assert_eq!(pose(&app, stable).translation, stable_overlay);
}

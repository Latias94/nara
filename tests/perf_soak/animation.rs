use super::*;
use nara_animation::{
    AnimationPlayer, AnimationPlugin, AnimationTargetEntities, Easing, KeyframeValue,
    PropertyAnimationClip, PropertyKeyframe, PropertyPlaybackMode, PropertyTrack, Tween2d,
    TweenPlugin,
};
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Vec2, Vec3};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::spatial::Transform;
use std::time::Duration;

#[test]
fn animation() {
    benchmark(workload);
}

fn workload(bench: &mut Bench) {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin, TweenPlugin))
        .unwrap();
    let length = Duration::from_secs(4);
    let key = |time, value| {
        PropertyKeyframe::new(
            time,
            KeyframeValue::Vec3(Vec3::splat(value)),
            Easing::Linear,
        )
    };
    let child = "4f99b200-2a5e-4872-8d3d-000000000002".parse().unwrap();
    let track = PropertyTrack::new(
        Some(child),
        ComponentTypeId::new(Transform::COMPONENT_ID),
        "translation".parse().unwrap(),
        vec![key(Duration::ZERO, 0.), key(length, 4.)],
    )
    .unwrap();
    let clip = add_asset(
        app.world_mut().unwrap(),
        PropertyAnimationClip::new(length, PropertyPlaybackMode::Once, vec![track], vec![])
            .unwrap(),
    )
    .unwrap();
    step(&mut app);
    let baseline = app.world().entity_count();
    let mut run = |measure: Option<&mut Bench>| {
        let world = app.world_mut().unwrap();
        let ids = (0..256)
            .map(|_| {
                let target = world.spawn(Transform::default()).id();
                let owner = world
                    .spawn((
                        AnimationTargetEntities::new([(child, target)].into()),
                        Transform::default(),
                        AnimationPlayer::new(clip),
                        Tween2d::new(length, Easing::QuadIn).with_scale(Vec2::ONE, Vec2::splat(2.)),
                    ))
                    .id();
                (owner, target)
            })
            .collect::<Vec<_>>();
        for _ in 0..10 {
            step(&mut app);
        }
        let measured = measure.is_some();
        if let Some(bench) = measure {
            bench.steady("animation", 120, 0, 0, || step(&mut app));
        }
        let world = app.world_mut().unwrap();
        for (id, target) in ids {
            let t = world.get::<Transform>(id).unwrap();
            assert!(t.scale.x > 1.);
            let translated = world.get::<Transform>(target).unwrap().translation.x;
            assert!(translated > if measured { 2. } else { 0. });
            assert!(world.get::<AnimationPlayer>(id).unwrap().error().is_none());
            assert!(world.despawn(id));
            assert!(world.despawn(target));
            assert!(world.get::<AnimationTargetEntities>(id).is_none());
            assert!(world.get::<AnimationPlayer>(id).is_none());
        }
        step(&mut app);
        assert_eq!(app.world().entity_count(), baseline);
    };
    run(Some(bench));
    bench.soak("animation", 3, || run(None));
}

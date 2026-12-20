#[path = "../support/animation_graph.rs"]
mod fixtures;

use fixtures::{app, graph, ms, once, player, pose, translation};
use nara_animation::{
    AnimationTargetEntities, PropertyAnimationError,
    graph::{AnimationGraphError, AnimationGraphPlayer, AnimationState, StateMachineBuilder},
};
use nara_app::{App, FixedBytes};
use nara_core::{EntityUuid, Vec3};
use nara_ecs::Entity;
use nara_scene::spatial::Transform3d;

fn snapshot(app: &App, pairs: &[(Entity, Entity)]) -> Vec<u8> {
    let mut entities = Vec::new();
    app.fixed_checkpoint_entities(&mut entities);
    entities.sort_unstable();
    entities.dedup();
    let mut expected: Vec<_> = pairs
        .iter()
        .flat_map(|&(owner, target)| [owner, target])
        .collect();
    expected.sort_unstable();
    assert_eq!(entities, expected);
    let mut bytes = FixedBytes::new(&|e| Some(e.to_bits()));
    app.encode_fixed_checkpoints(&entities, &mut bytes);
    bytes.try_finish().unwrap()
}

#[test]
fn recycled_targets_rebind_and_replay_250_state_machines() {
    let mut app = app();
    let key: EntityUuid = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let bind = |target| AnimationTargetEntities::new([(key, target)].into());
    let world = app.world_mut().unwrap();
    let mut machine = StateMachineBuilder::new();
    for (name, axis) in [("slide", Vec3::X), ("rise", Vec3::Y)] {
        let track = translation(Some(key), [(0, Vec3::ZERO), (100, axis * 4.0)]);
        let node = once(world, 100, [track]);
        machine.add_state(AnimationState::new(name, node)).unwrap();
    }
    let handle = graph(world, machine.build("slide").unwrap(), []);

    for _ in 0..2 {
        let world = app.world_mut().unwrap();
        let mut pairs: Vec<_> = (0..250)
            .map(|_| {
                let target = world.spawn(Transform3d::IDENTITY).id();
                let owner = world
                    .spawn((AnimationGraphPlayer::new(handle), bind(target)))
                    .id();
                (owner, target)
            })
            .collect();
        app.step_fixed_simulation(ms(25)).unwrap();
        for (_, target) in &mut pairs {
            assert_eq!(pose(&app, *target).translation, Vec3::X);
            let world = app.world_mut().unwrap();
            assert!(world.despawn(*target));
            *target = world.spawn(Transform3d::IDENTITY).id();
        }

        // Leave a stale binding for one tick. Its replacement must receive no writes.
        app.step_fixed_simulation(ms(25)).unwrap();
        for &(owner, target) in &pairs {
            assert_eq!(pose(&app, target).translation, Vec3::ZERO);
            assert!(matches!(
                player(&app, owner).error(),
                Some(AnimationGraphError::Property(PropertyAnimationError::MissingTarget(id)))
                    if *id == key
            ));
            let world = app.world_mut().unwrap();
            world.entity_mut(owner).insert(bind(target));
            world
                .get_mut::<AnimationGraphPlayer>(owner)
                .unwrap()
                .travel_state("root", "rise")
                .unwrap();
        }
        app.step_fixed_simulation(ms(25)).unwrap();
        for &(owner, target) in &pairs {
            assert!(player(&app, owner).error().is_none());
            assert_eq!(player(&app, owner).current_state(), Some("rise"));
            assert_eq!(pose(&app, target).translation, Vec3::Y);
        }

        let saved = app.capture_fixed_timeline().unwrap();
        let before = snapshot(&app, &pairs);
        app.step_fixed_simulation(ms(25)).unwrap();
        let after = snapshot(&app, &pairs);
        assert_ne!(before, after);
        for &(_, target) in &pairs {
            assert_eq!(pose(&app, target).translation, Vec3::Y * 2.0);
        }
        app.restore_fixed_timeline(&saved).unwrap();
        assert_eq!(snapshot(&app, &pairs), before);
        for &(_, target) in &pairs {
            app.world_mut()
                .unwrap()
                .entity_mut(target)
                .insert(Transform3d::from_translation(Vec3::Y));
        }
        app.step_fixed_simulation(ms(25)).unwrap();
        assert_eq!(snapshot(&app, &pairs), after);
        for (owner, target) in pairs {
            assert_eq!(pose(&app, target).translation, Vec3::Y * 2.0);
            let world = app.world_mut().unwrap();
            assert!(world.despawn(owner));
            assert!(world.despawn(target));
        }
        app.step_fixed_simulation(ms(25)).unwrap();
        snapshot(&app, &[]);
    }
}

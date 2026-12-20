use std::collections::HashMap;

use nara_ecs::{Changed, Component, Entity, World};

#[derive(Component)]
struct Slot(usize);

#[derive(Component)]
struct Tagged;

#[test]
fn archetype_moves_preserve_change_ticks_and_recycle_generations() {
    let mut world = World::new();
    // Bevy stores its default query filters on a resource entity.
    let baseline = world.entity_count();
    let mut previous = HashMap::new();
    let mut live = world.query::<(Entity, &Slot, Option<&Tagged>)>();
    let mut changed = world.query_filtered::<Entity, Changed<Slot>>();

    for round in 0..10 {
        let mut entities = Vec::with_capacity(1_000);
        let mut recycled = 0;
        for i in 0..1_000 {
            let entity = world.spawn(Slot(i)).id();
            if let Some(old) = previous.insert(entity.index(), entity) {
                recycled += 1;
                assert_eq!(entity.generation(), old.generation().after_versions(1));
                assert!(world.get_entity(old).is_err());
            }
            entities.push(entity);
        }
        // Bevy batches freed indices, so the last partial batch can stay local.
        if round > 0 {
            assert!(recycled > 0);
        }
        assert_eq!(world.entity_count(), baseline + 1_000);
        assert_eq!(changed.iter(&world).count(), entities.len());
        world.clear_trackers();

        for (i, &entity) in entities.iter().enumerate() {
            world.entity_mut(entity).insert(Tagged);
            if i % 2 == 0 {
                world.get_mut::<Slot>(entity).unwrap().0 += 1_000;
            }
            if i % 3 == 0 {
                world.entity_mut(entity).remove::<Tagged>();
            }
        }

        let mut seen = [false; 1_000];
        for (entity, slot, tag) in live.iter(&world) {
            let i = slot.0 % 1_000;
            assert_eq!(entities[i], entity);
            assert!(!seen[i]);
            seen[i] = true;
            assert_eq!(tag.is_some(), i % 3 != 0);
        }
        assert!(seen.into_iter().all(|visited| visited));
        let mut dirty: Vec<_> = changed.iter(&world).collect();
        let mut expected: Vec<_> = entities.iter().step_by(2).copied().collect();
        dirty.sort_unstable();
        expected.sort_unstable();
        assert_eq!(dirty, expected);

        for entity in entities {
            assert!(world.despawn(entity));
            assert!(world.get_entity(entity).is_err());
        }
        assert_eq!(world.entity_count(), baseline);
        assert_eq!(live.iter(&world).count(), 0);
        assert_eq!(changed.iter(&world).count(), 0);
        world.clear_trackers();
    }
}

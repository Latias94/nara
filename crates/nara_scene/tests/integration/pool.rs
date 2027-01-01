use nara_ecs::{Component, Disabled, Entity, World};
use nara_scene::prelude::{EntityPool, EntityPoolConfig, PoolStats};

#[derive(Component)]
struct Tag(u32);

fn spawn(world: &mut World) -> Entity {
    world.spawn(Tag(0)).id()
}

fn pool(max_idle: usize) -> EntityPool {
    let mut pool = EntityPool::default();
    pool.register_pool(
        "bullet",
        EntityPoolConfig {
            initial_capacity: 2,
            max_idle,
        },
    );
    pool
}

#[test]
fn warm_entities_are_hidden_and_reuse_is_lifo_with_hooks() {
    let mut world = World::new();
    let mut pool = pool(2);
    let mut ids = Vec::new();
    assert_eq!(
        pool.prewarm(&mut world, "bullet", 4, |world| {
            let entity = spawn(world);
            ids.push(entity);
            entity
        }),
        2
    );
    assert_eq!(world.query::<&Tag>().iter(&world).count(), 0);
    let entity = pool.acquire(
        &mut world,
        "bullet",
        |_| unreachable!(),
        |world, entity| {
            assert!(world.get::<Disabled>(entity).is_none());
            world.get_mut::<Tag>(entity).unwrap().0 = 3;
        },
    );
    assert_eq!(entity, ids[1]);
    assert_eq!(world.query::<&Tag>().iter(&world).count(), 1);
    assert!(pool.release(&mut world, entity, |world, entity| {
        world.get_mut::<Tag>(entity).unwrap().0 += 1;
    }));
    assert!(world.get::<Disabled>(entity).is_some());
    assert!(!pool.release(&mut world, entity, |_, _| unreachable!()));
    let reused = pool.acquire(&mut world, "bullet", spawn, |world, entity| {
        assert_eq!(world.get::<Tag>(entity).unwrap().0, 4);
    });
    assert_eq!(reused, entity);
    pool.clear(&mut world, "bullet");
    assert!(world.get_entity(ids[0]).is_err());
    assert!(world.get_entity(reused).is_ok());
    assert_eq!(
        pool.stats("bullet"),
        PoolStats {
            active: 1,
            idle: 0,
            total_spawns: 2,
            total_reuses: 2,
            total_evictions: 1
        }
    );
}

#[test]
fn excess_releases_evict_and_foreign_releases_are_rejected() {
    let mut world = World::new();
    let mut bullets = pool(1);
    let a = bullets.acquire(&mut world, "bullet", spawn, |world, entity| {
        world.get_mut::<Tag>(entity).unwrap().0 = 1
    });
    let b = bullets.acquire(&mut world, "bullet", spawn, |_, _| {});
    assert!(!pool(1).release(&mut world, a, |_, _| unreachable!()));
    assert!(bullets.release(&mut world, a, |world, entity| assert_eq!(
        world.get::<Tag>(entity).unwrap().0,
        1
    )));
    assert!(bullets.release(&mut world, b, |_, _| {}));
    assert!(world.get_entity(a).is_ok());
    assert!(world.get_entity(b).is_err());
    assert_eq!(bullets.stats("bullet").total_evictions, 1);
    assert_eq!(bullets.stats("bullet").active, 0);
}

#[test]
fn zero_idle_limit_evicts_on_release_and_never_calls_the_prewarm_factory() {
    let mut world = World::new();
    let mut pool = pool(0);
    assert_eq!(pool.prewarm(&mut world, "bullet", 1, |_| unreachable!()), 0);
    let entity = pool.acquire(&mut world, "bullet", spawn, |_, _| {});
    assert!(pool.release(&mut world, entity, |_, _| {}));
    assert!(world.get_entity(entity).is_err());
    assert_eq!(pool.stats("bullet").total_evictions, 1);
}

#[test]
fn external_despawns_free_capacity_and_stale_ids_are_skipped() {
    let mut world = World::new();
    let mut pool = pool(1);
    let first = pool.acquire(&mut world, "bullet", spawn, |_, _| {});
    pool.release(&mut world, first, |_, _| {});
    world.despawn(first);
    assert_eq!(pool.stats("bullet").idle, 0);
    let second = pool.acquire(&mut world, "bullet", spawn, |_, _| {});
    assert_ne!(first, second);
    assert_eq!(pool.stats("bullet").total_reuses, 0);
    world.despawn(second);
    assert_eq!(pool.stats("bullet").active, 0);
    assert!(!pool.release(&mut world, second, |_, _| unreachable!()));
    assert_eq!(pool.prewarm(&mut world, "bullet", 1, spawn), 1);
}

#[test]
fn pressure_trims_oldest_live_idle_once_and_caps_future_returns() {
    use nara_core::MemoryPressureLevel::*;
    for (max, elevated) in [(0, 0), (1, 0), (8, 4), (usize::MAX, 3)] {
        let mut world = World::new();
        let mut pool = pool(max);
        let active = pool.acquire(&mut world, "bullet", spawn, |_, _| {});
        let mut ids = Vec::new();
        let initial = pool.prewarm(&mut world, "bullet", 8, |w| {
            let e = spawn(w);
            ids.push(e);
            e
        });
        if initial > 1 {
            world.despawn(ids[0]);
        }
        for _ in 0..1000 {
            pool.trim_for_pressure(&mut world, Elevated);
        }
        let live = initial - usize::from(initial > 1);
        assert_eq!(pool.stats("bullet").idle, elevated);
        assert_eq!(
            pool.stats("bullet").total_evictions,
            (live - elevated) as u64
        );
        assert_eq!(pool.prewarm(&mut world, "bullet", 1, |_| unreachable!()), 0);
        let mut hooks = 0;
        if elevated > 0 {
            let hot = pool.acquire(&mut world, "bullet", spawn, |_, _| {});
            assert_eq!(Some(&hot), ids.last());
            assert!(pool.release(&mut world, hot, |_, _| hooks += 1));
        }
        pool.trim_for_pressure(&mut world, Critical);
        assert_eq!(pool.stats("bullet").active, 1);
        assert_eq!(pool.stats("bullet").idle, 0);
        assert_eq!(pool.prewarm(&mut world, "bullet", 3, |_| unreachable!()), 0);
        assert!(pool.release(&mut world, active, |_, _| hooks += 1));
        assert_eq!(hooks, 1 + usize::from(elevated > 0));
        assert_eq!(pool.stats("bullet").total_evictions, live as u64 + 1);
        pool.trim_for_pressure(&mut world, Nominal);
        assert_eq!(pool.stats("bullet").idle, 0);
        assert_eq!(pool.prewarm(&mut world, "bullet", 12, spawn), 12.min(max));
    }
}

#[test]
fn evicting_pooled_ancestors_preserves_active_descendants_and_release_hooks() {
    use nara_core::MemoryPressureLevel::Critical;
    use nara_ecs::ChildOf;
    for key in ["bullet", "other"] {
        for immediate in [false, true] {
            let mut world = World::new();
            let mut pool = pool(2);
            let parent = pool.acquire(&mut world, "bullet", spawn, |_, _| {});
            let branch = world.spawn(ChildOf(parent)).id();
            let child = pool.acquire(&mut world, key, spawn, |_, _| {});
            world
                .entity_mut(child)
                .insert(ChildOf(if immediate { parent } else { branch }));
            if immediate {
                pool.trim_for_pressure(&mut world, Critical);
            }
            assert!(pool.release(&mut world, parent, |_, _| {}));
            pool.trim_for_pressure(&mut world, Critical);
            assert!(world.get_entity(parent).is_err());
            assert!(world.get_entity(branch).is_err());
            assert!(world.get::<ChildOf>(child).is_none());
            assert_eq!(pool.stats(key).active, 1);
            let mut released = false;
            assert!(pool.release(&mut world, child, |_, _| released = true));
            assert!(released);
            assert_eq!(pool.stats(key).active, 0);
        }
    }
}

#[test]
fn elevated_registration_retains_a_reusable_subtree_and_preserves_disabled_children() {
    use nara_ecs::ChildOf;
    let mut world = World::new();
    let mut pool = EntityPool::default();
    pool.trim_for_pressure(&mut world, nara_core::MemoryPressureLevel::Elevated);
    let root = pool.acquire(&mut world, "new", spawn, |_, _| {});
    let child = world.spawn(ChildOf(root)).id();
    let grandchild = world.spawn(ChildOf(child)).id();
    let hidden = world.spawn((ChildOf(root), Disabled)).id();
    assert!(pool.release(&mut world, root, |_, _| {}));
    for id in [root, child, grandchild, hidden] {
        assert!(world.get::<Disabled>(id).is_some());
    }
    assert_eq!(root, pool.acquire(&mut world, "new", spawn, |_, _| {}));
    for id in [root, child, grandchild] {
        assert!(world.get::<Disabled>(id).is_none());
    }
    assert!(world.get::<Disabled>(hidden).is_some());
}

#[test]
fn release_hook_can_despawn_or_transfer_to_another_pool() {
    let mut world = World::new();
    let mut first = pool(2);
    let mut second = pool(2);
    let root = first.acquire(&mut world, "bullet", spawn, |_, _| {});
    first.release(&mut world, root, |w, e| {
        w.despawn(e);
    });
    let next = first.acquire(&mut world, "bullet", spawn, |_, _| {});
    assert!(!first.release(&mut world, next, |w, e| {
        second.acquire(w, "bullet", |_| e, |_, _| {});
    }));
    assert_eq!(first.stats("bullet").idle, 0);
    assert_eq!(second.stats("bullet").active, 1);
    assert!(world.get::<Disabled>(next).is_none());
}

#[test]
fn clear_does_not_reenable_parked_children_and_pop_skips_reparented_children() {
    use nara_ecs::ChildOf;

    let mut world = World::new();
    let mut pool = EntityPool::default();
    pool.register_pool(
        "unit",
        EntityPoolConfig {
            initial_capacity: 0,
            max_idle: 4,
        },
    );

    // 1) clear() must evict idle roots directly while children are still Disabled
    // (so On<Despawn<Disabled>> fires for the parked child, and a child detached while
    // parked keeps its Disabled state untouched).
    let despawned_while_disabled = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Entity>::new()));
    let log_despawn = despawned_while_disabled.clone();
    world.add_observer(
        move |ev: nara_ecs::On<nara_ecs::lifecycle::Despawn<Disabled>>| {
            log_despawn.lock().unwrap().push(ev.entity);
        },
    );
    let parent = pool.acquire(&mut world, "unit", |w| w.spawn_empty().id(), |_, _| {});
    let child = world.spawn(ChildOf(parent)).id();
    let detached_before_clear = world.spawn(ChildOf(parent)).id();
    let other_holder = world.spawn_empty().id();
    assert!(pool.release(&mut world, parent, |_, _| {}));
    assert!(world.get::<Disabled>(child).is_some());
    assert!(world.get::<Disabled>(detached_before_clear).is_some());
    world
        .entity_mut(detached_before_clear)
        .insert(ChildOf(other_holder));
    despawned_while_disabled.lock().unwrap().clear();
    pool.clear(&mut world, "unit");
    assert!(
        world.get::<Disabled>(detached_before_clear).is_some(),
        "clear() must not re-enable a child detached while parked"
    );
    assert!(
        despawned_while_disabled.lock().unwrap().contains(&child),
        "clear() must despawn parked child while it still carries Disabled (not via pop())"
    );

    // 2) pop() must not remove Disabled from a child reparented away while parked.
    let parent2 = pool.acquire(&mut world, "unit", |w| w.spawn_empty().id(), |_, _| {});
    let other_root = world.spawn_empty().id();
    let child2 = world.spawn(ChildOf(parent2)).id();
    assert!(pool.release(&mut world, parent2, |_, _| {}));
    assert!(world.get::<Disabled>(child2).is_some());
    world.entity_mut(child2).insert(ChildOf(other_root));
    let reused = pool.acquire(&mut world, "unit", |w| w.spawn_empty().id(), |_, _| {});
    assert_eq!(reused, parent2);
    assert!(
        world.get::<Disabled>(child2).is_some(),
        "detached child must keep its Disabled state when former parent is reused"
    );
}

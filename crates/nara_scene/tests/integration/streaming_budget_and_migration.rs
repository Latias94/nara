use std::{
    f32::consts::FRAC_PI_2,
    sync::Arc,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak},
};
use nara_core::{AssetId, EntityUuid, Quat, Vec3};
use nara_ecs::{ChildOf, Component, Messages, Resource};
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog, Schema};
use nara_scene::{
    ChunkEntityPersistedState, EntityIdentity, FloatingOrigin3d, MigrationTarget, Name,
    OwnershipTarget, PartitionChunkLedger, PartitionEntityStateAppliers, PartitionTrackedEntity,
    PersistentPlacement, PersistentPlacementId, RegionId, RegisterSceneComponent,
    SceneChunkLifecycleEvent, SceneChunkLifecyclePhase, SceneError, SceneEvent, SceneLoadState,
    SceneManager, SceneMember, ScenePlugin, SceneWorkBudget, StreamingSource3d,
    WorldOriginOffset3d, WorldPartitionCell, WorldPartitionGrid, WorldPartitionPlugin,
    WorldPartitionState,
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    cook::cook_flattened_scene,
    spatial::{GlobalTransform, SpatialPlugin, Transform},
};

#[derive(Component, Schema, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[schema(crate = "nara_reflect", id = "test.w109b.DoorState", version = 1)]
struct DoorState {
    open: bool,
}

#[derive(Component, Schema, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[schema(crate = "nara_reflect", id = "test.w109b.NpcTag", version = 1)]
struct NpcTag {
    tier: u32,
}

#[derive(Resource, Default)]
struct SpawnObserverLog {
    identities: Vec<EntityUuid>,
    doors_at_add: Vec<(EntityUuid, bool)>,
}

fn asset_id(tag: u8) -> AssetId {
    format!("0193f900-1111-7000-8000-0000000000{tag:02x}")
        .parse()
        .unwrap()
}

fn entity_uuid(scene_tag: u8, slot: u8) -> EntityUuid {
    format!("0193f900-2222-7000-8000-00000000{scene_tag:02x}{slot:02x}")
        .parse()
        .unwrap()
}

fn catalog() -> ComponentSchemaCatalog {
    let mut schemas = builtin_component_schemas().unwrap();
    schemas.push(DoorState::type_schema().unwrap());
    schemas.push(NpcTag::type_schema().unwrap());
    ComponentSchemaCatalog::from_components(schemas).unwrap()
}

fn build_source(docs: Vec<(AssetId, SceneDocument)>) -> RuntimeAssetSource {
    let schemas = catalog();
    let cooked: Vec<(AssetId, Vec<u8>)> = docs
        .into_iter()
        .map(|(id, doc)| (id, cook_flattened_scene(&doc, &schemas).unwrap().bytes))
        .collect();
    let inputs: Vec<_> = cooked
        .iter()
        .map(|(id, bytes)| NpakInput::new(*id, NpakEntryKind::Scene, bytes, NpakCompression::None))
        .collect();
    RuntimeAssetSource::from_npak_archive(Arc::new(
        NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap(),
    ))
}

fn base_app(source: RuntimeAssetSource) -> App {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        WorldPartitionPlugin,
    ))
    .unwrap();
    app.register_scene_component::<DoorState>().unwrap();
    app.register_scene_component::<NpcTag>().unwrap();
    app.set_asset_source(source).unwrap();
    app
}

fn multi_entity_doc(scene: AssetId, tag: u8, count: u8, base_x: f32) -> SceneDocument {
    let mut doc = SceneDocument::new(scene.to_string().parse().unwrap());
    for slot in 1..=count {
        let mut ent = SceneEntity::new(entity_uuid(tag, slot), format!("Entity_{tag}_{slot}"));
        ent.set(&Transform::from_xyz(base_x + f32::from(slot), 2.0, -5.0))
            .unwrap();
        ent.set(&NpcTag {
            tier: u32::from(slot),
        })
        .unwrap();
        doc.entities.push(ent);
    }
    doc
}

fn until<T>(app: &mut App, mut check: impl FnMut(&App) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if let Some(val) = check(app) {
            return val;
        }
        assert!(Instant::now() < deadline, "test condition did not settle");
        std::thread::yield_now();
    }
}

#[test]
fn budgeted_offworld_preparing_and_mid_prepare_cancellation_leaves_zero_residue() {
    let scene_a = asset_id(1);
    let scene_b = asset_id(2);
    let source = build_source(vec![
        (scene_a, multi_entity_doc(scene_a, 1, 6, 0.0)),
        (scene_b, multi_entity_doc(scene_b, 2, 6, 100.0)),
    ]);
    let mut app = base_app(source);
    let world = app.world_mut().unwrap();
    world.init_resource::<SpawnObserverLog>();
    world
        .register_component_hooks::<EntityIdentity>()
        .on_add(|mut world, ctx| {
            let uuid = world.get::<EntityIdentity>(ctx.entity).unwrap().0;
            world
                .resource_mut::<SpawnObserverLog>()
                .identities
                .push(uuid);
        });
    // Strict deterministic budget: 1 column and 2 rows shared across ALL pending prepares per tick.
    world.insert_resource(SceneWorkBudget::deterministic(1, 2, 16));

    // Preload assets into residency so LoadingScene finishes immediately and Preparing runs under budget.
    nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, scene_a).unwrap();
    nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, scene_b).unwrap();

    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);
    let mut manager = world.resource_mut::<SceneManager>();
    let inst_a = manager.load_region_scene(region_a);
    let inst_b = manager.load_region_scene(region_b);
    let mut scene_events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();

    // Tick 1: shared budget decodes only 2 rows of scene A; scene B hasn't even decoded a row yet.
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let world = app.world();
        let manager = world.resource::<SceneManager>();
        assert!(
            matches!(
                manager.state(inst_a),
                Some(SceneLoadState::Preparing {
                    decoded_rows: 2,
                    ..
                })
            ),
            "expected scene A to pause mid-prepare at 2 decoded rows, got {:?}",
            manager.state(inst_a)
        );
        assert!(
            matches!(
                manager.state(inst_b),
                Some(SceneLoadState::Preparing {
                    decoded_rows: 0,
                    ..
                })
            ),
            "expected shared global budget to hold scene B at 0 rows while scene A consumed step budget, got {:?}",
            manager.state(inst_b)
        );
        // Zero entities spawned in live World, zero observers, zero SceneMember or GlobalTransform residue!
        assert!(world.resource::<SpawnObserverLog>().identities.is_empty());
        assert_eq!(
            world
                .iter_entities()
                .filter(|e| e.contains::<SceneMember>())
                .count(),
            0
        );
        assert_eq!(
            world
                .iter_entities()
                .filter(|e| e.contains::<GlobalTransform>())
                .count(),
            0
        );
    }

    // Cancel scene B mid-prepare!
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst_b);
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let world = app.world();
        let manager = world.resource::<SceneManager>();
        assert_eq!(manager.state(inst_b), None);
        assert!(world.resource::<SpawnObserverLog>().identities.is_empty());
        let events: Vec<_> = scene_events.read(world.resource()).cloned().collect();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SceneEvent::Unloaded { instance, .. } if *instance == inst_b)),
            "cancelling unpublished scene B must NEVER emit SceneEvent::Unloaded: {events:?}"
        );
    }

    // Continue stepping until scene A completes Preparing -> Ready.
    let mut saw_preparing_ticks = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        match app.world().resource::<SceneManager>().state(inst_a) {
            Some(SceneLoadState::Preparing { .. }) => saw_preparing_ticks += 1,
            Some(SceneLoadState::Ready) => break,
            other => panic!("unexpected scene A state: {other:?}"),
        }
        assert!(Instant::now() < deadline);
    }
    assert!(
        saw_preparing_ticks >= 4,
        "expected multi-frame off-world prepare"
    );

    let world = app.world();
    let log = world.resource::<SpawnObserverLog>();
    assert_eq!(log.identities.len(), 6);
    assert!(
        log.identities
            .iter()
            .all(|uuid| (1..=6).any(|slot| *uuid == entity_uuid(1, slot))),
        "only scene A entities may ever be spawned"
    );
    assert_eq!(
        world
            .iter_entities()
            .filter(|e| e.get::<SceneMember>() == Some(&SceneMember(inst_b)))
            .count(),
        0
    );
}

#[test]
fn mid_prepare_origin_rebase_keeps_atomic_publish_coherent_with_live_origin() {
    let scene_a = asset_id(3);
    let actor_uuid = entity_uuid(3, 1);
    let mut doc = SceneDocument::new(scene_a.to_string().parse().unwrap());
    let mut actor = SceneEntity::new(actor_uuid, "FarActor");
    actor
        .set(&Transform::from_xyz(10_000.0, 2.5, -500.0))
        .unwrap();
    actor.set(&NpcTag { tier: 7 }).unwrap();
    doc.entities.push(actor);
    for slot in 2..=6 {
        let mut filler = SceneEntity::new(entity_uuid(3, slot), format!("Filler_{slot}"));
        filler
            .set(&Transform::from_xyz(
                10_000.0 + f32::from(slot),
                0.0,
                -500.0,
            ))
            .unwrap();
        filler
            .set(&NpcTag {
                tier: u32::from(slot),
            })
            .unwrap();
        doc.entities.push(filler);
    }

    let mut app = base_app(build_source(vec![(scene_a, doc)]));
    let world = app.world_mut().unwrap();
    nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, scene_a).unwrap();
    world.insert_resource(SceneWorkBudget::deterministic(1, 2, 64));

    let region = RegionId::new(scene_a, [1, 0, 0]);
    let inst = world
        .resource_mut::<SceneManager>()
        .load_region_scene(region);

    // Tick 1: enters Preparing off-world (0 entities spawned).
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<SceneManager>()
            .state(inst)
            .is_some_and(SceneLoadState::is_preparing)
    );

    // Mid-prepare: trigger a real FloatingOrigin3d rebase by (9_000, 0, -400)!
    let anchor = app
        .world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(9_000.0, 0.0, -400.0)))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 1);
    app.world_mut().unwrap().despawn(anchor);

    // Finish preparing -> atomic publish.
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst) == Some(&SceneLoadState::Ready))
            .then_some(())
    });

    let world = app.world();
    let actor_entity = world.resource::<SceneManager>().entities(inst).unwrap()[&actor_uuid];
    let local = world.get::<Transform>(actor_entity).unwrap();
    assert!(
        local
            .translation
            .abs_diff_eq(Vec3::new(1_000.0, 2.5, -100.0), 1e-3),
        "mid-prepare origin rebase must shift published roots to live origin, got {:?}",
        local.translation
    );
    let global = world.get::<GlobalTransform>(actor_entity).unwrap();
    assert!(
        global
            .translation()
            .abs_diff_eq(Vec3::new(1_000.0, 2.5, -100.0), 1e-3),
        "global transform must match rebased local pose, got {:?}",
        global.translation()
    );
}

#[test]
fn pre_ready_zero_pop_in_appliers_rollback_and_bounded_retiring() {
    let scene_a = asset_id(4);
    let chest_uuid = entity_uuid(4, 1);
    let lock_uuid = entity_uuid(4, 2);
    let door_uuid = entity_uuid(4, 3);
    let landmark_uuid = entity_uuid(4, 4);
    let extra1_uuid = entity_uuid(4, 5);
    let extra2_uuid = entity_uuid(4, 6);

    let mut doc = SceneDocument::new(scene_a.to_string().parse().unwrap());
    let mut chest = SceneEntity::new(chest_uuid, "Chest");
    chest.set(&Transform::from_xyz(4.0, 0.0, 0.0)).unwrap();
    let mut lock = SceneEntity::new(lock_uuid, "ChestLock");
    lock.parent = Some(chest_uuid);
    lock.set(&Transform::from_xyz(0.0, 0.5, 0.0)).unwrap();
    let mut door = SceneEntity::new(door_uuid, "Door");
    door.set(&Transform::from_xyz(8.0, 0.0, 0.0)).unwrap();
    door.set(&DoorState { open: false }).unwrap();
    let mut landmark = SceneEntity::new(landmark_uuid, "Landmark");
    landmark.set(&Transform::from_xyz(12.0, 0.0, 0.0)).unwrap();
    let mut extra1 = SceneEntity::new(extra1_uuid, "Extra1");
    extra1.set(&Transform::from_xyz(14.0, 0.0, 0.0)).unwrap();
    let mut extra2 = SceneEntity::new(extra2_uuid, "Extra2");
    extra2.set(&Transform::from_xyz(15.0, 0.0, 0.0)).unwrap();
    doc.entities
        .extend([chest, lock, door, landmark, extra1, extra2]);

    let mut app = base_app(build_source(vec![(scene_a, doc)]));
    let region = RegionId::new(scene_a, [0, 0, -3]);
    {
        let world = app.world_mut().unwrap();
        nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, scene_a).unwrap();
        world.init_resource::<PartitionChunkLedger>();
        world.init_resource::<SpawnObserverLog>();
        world
            .register_component_hooks::<EntityIdentity>()
            .on_add(|mut world, ctx| {
                let uuid = world.get::<EntityIdentity>(ctx.entity).unwrap().0;
                let door_open = world.get::<DoorState>(ctx.entity).map(|d| d.open);
                let mut log = world.resource_mut::<SpawnObserverLog>();
                log.identities.push(uuid);
                if let Some(open) = door_open {
                    log.doors_at_add.push((uuid, open));
                }
            });
        world
            .resource_mut::<PartitionEntityStateAppliers>()
            .register_component::<DoorState>("door_state", |door, ctx| {
                match ctx.state.get("open").map(String::as_str) {
                    Some("true") => {
                        door.open = true;
                        Ok(())
                    }
                    Some("false") => {
                        door.open = false;
                        Ok(())
                    }
                    Some("corrupt") => Err("corrupt door state".into()),
                    _ => Ok(()),
                }
            });
    }

    // Visit 1: load region, despawn Chest (with child Lock), mutate Door -> open=true.
    let inst1 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst1) == Some(&SceneLoadState::Ready))
            .then_some(())
    });
    assert_eq!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .chunk_visit_count(region),
        1
    );
    {
        let world = app.world_mut().unwrap();
        world.resource_scope(|world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
            assert!(ledger.despawn_and_record_region(world, region, chest_uuid));
            ledger.record_region_mutated_in_world(world, region, door_uuid, "open", "true");
        });
        world.resource_mut::<SceneManager>().despawn_scene(inst1);
    }
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(inst1)
            .is_none()
            .then_some(())
    });

    // Clear spawn hook log BEFORE Visit 2 to prove Chest AND its child Lock NEVER spawn!
    {
        let mut log = app.world_mut().unwrap().resource_mut::<SpawnObserverLog>();
        log.identities.clear();
        log.doors_at_add.clear();
    }

    // Visit 2: reload region -> verify zero pop-in on the VERY FIRST frame Ready is seen!
    let inst2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region);
    let mut ready_seen = false;
    for _ in 0..16 {
        app.update_with_delta(Duration::ZERO).unwrap();
        if app.world().resource::<SceneManager>().state(inst2) == Some(&SceneLoadState::Ready) {
            ready_seen = true;
            let world = app.world();
            let log = world.resource::<SpawnObserverLog>();
            assert!(
                !log.identities.contains(&chest_uuid),
                "Despawned Chest must NEVER be spawned in ECS!"
            );
            assert!(
                !log.identities.contains(&lock_uuid),
                "Descendant ChestLock of Despawned Chest must NEVER be spawned in ECS!"
            );
            let door_entity = world.resource::<SceneManager>().entities(inst2).unwrap()[&door_uuid];
            assert!(
                world.get::<DoorState>(door_entity).unwrap().open,
                "Mutated Door must have applied DoorState::open == true on the very first Ready frame!"
            );
            assert_eq!(
                world
                    .get::<ChunkEntityPersistedState>(door_entity)
                    .unwrap()
                    .region,
                region
            );
            assert_eq!(
                world
                    .resource::<PartitionChunkLedger>()
                    .chunk_visit_count(region),
                2
            );
            break;
        }
    }
    assert!(ready_seen);

    // Test bounded Retiring across multiple steps (4 live entities, retire budget = 2/step)!
    let mut lifecycle_cursor = app
        .world()
        .resource::<Messages<SceneChunkLifecycleEvent>>()
        .get_cursor_current();
    let mut scene_cursor = app
        .world()
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    {
        let world = app.world_mut().unwrap();
        world.insert_resource(SceneWorkBudget::deterministic(64, 4096, 2));
        world.resource_mut::<SceneManager>().despawn_scene(inst2);
    }

    // Tick 1 of Retiring: 2 of 4 entities despawned, Retiring emitted, ledger already detached!
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let world = app.world();
        assert!(
            matches!(
                world.resource::<SceneManager>().state(inst2),
                Some(SceneLoadState::Retiring {
                    remaining: 2,
                    total: 4
                })
            ),
            "expected bounded Retiring remaining=2/4, got {:?}",
            world.resource::<SceneManager>().state(inst2)
        );
        assert_eq!(
            world
                .resource::<PartitionChunkLedger>()
                .active_instance(region),
            None,
            "active partition index must detach immediately on Retiring"
        );
        let lc: Vec<_> = lifecycle_cursor.read(world.resource()).copied().collect();
        assert!(lc.iter().any(|e| {
            e.region == region
                && e.instance == inst2
                && e.phase == SceneChunkLifecyclePhase::Retiring
        }));
        assert!(scene_cursor.read(world.resource()).next().is_none());
    }

    // Tick 2 of Retiring: remaining 2 entities despawned -> Unloaded emitted!
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let world = app.world();
        assert_eq!(world.resource::<SceneManager>().state(inst2), None);
        assert_eq!(
            world.resource::<SceneManager>().lifecycle_state(inst2),
            SceneLoadState::Unloaded
        );
        let lc: Vec<_> = lifecycle_cursor.read(world.resource()).copied().collect();
        assert!(lc.iter().any(|e| {
            e.region == region
                && e.instance == inst2
                && e.phase == SceneChunkLifecyclePhase::Unloaded
        }));
        let se: Vec<_> = scene_cursor.read(world.resource()).cloned().collect();
        assert!(
            se.iter()
                .any(|e| matches!(e, SceneEvent::Unloaded { instance, .. } if *instance == inst2))
        );
    }

    // Test fallible applier rollback: corrupt state rejects publish cleanly without advancing visit_count!
    {
        let world = app.world_mut().unwrap();
        world.insert_resource(SceneWorkBudget::default());
        world
            .resource_mut::<PartitionChunkLedger>()
            .record_region_mutated(region, door_uuid, "open", "corrupt");
    }
    let inst3 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(inst3)
            .is_some_and(SceneLoadState::is_failed)
            .then_some(())
    });
    assert_eq!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .chunk_visit_count(region),
        2,
        "failed pre-publish applier must NOT advance visit_count"
    );
    assert_eq!(
        app.world()
            .iter_entities()
            .filter(|e| e.get::<SceneMember>() == Some(&SceneMember(inst3)))
            .count(),
        0,
        "failed pre-publish applier must roll back all staged entities"
    );
}

#[test]
fn durable_migration_matrix_multi_hop_return_unload_order_persistent_world_and_tracked_auto() {
    let scene_a = asset_id(10);
    let scene_b = asset_id(11);
    let scene_c = asset_id(12);

    let parent_uuid = entity_uuid(10, 1);
    let npc_uuid = entity_uuid(10, 2);
    let sword_uuid = entity_uuid(10, 3);
    let walker_uuid = entity_uuid(10, 4);
    let b_anchor_uuid = entity_uuid(11, 1);
    let c_anchor_uuid = entity_uuid(12, 1);

    let mut doc_a = SceneDocument::new(scene_a.to_string().parse().unwrap());
    let mut parent = SceneEntity::new(parent_uuid, "ScaledParent");
    parent
        .set(&Transform {
            translation: Vec3::new(10.0, 1.0, 0.0),
            rotation: Quat::from_rotation_y(FRAC_PI_2),
            scale: Vec3::splat(2.0),
        })
        .unwrap();
    let mut npc = SceneEntity::new(npc_uuid, "MerchantNpc");
    npc.parent = Some(parent_uuid);
    npc.set(&Transform::from_xyz(3.0, 0.5, 0.0)).unwrap();
    npc.set(&NpcTag { tier: 9 }).unwrap();
    let mut sword = SceneEntity::new(sword_uuid, "NpcSword");
    sword.parent = Some(npc_uuid);
    sword.set(&Transform::from_xyz(0.0, 1.0, 0.5)).unwrap();
    let mut walker = SceneEntity::new(walker_uuid, "AutoWalker");
    walker.set(&Transform::from_xyz(5.0, 0.0, 0.0)).unwrap();
    doc_a.entities.extend([parent, npc, sword, walker]);

    let mut doc_b = SceneDocument::new(scene_b.to_string().parse().unwrap());
    let mut b_anchor = SceneEntity::new(b_anchor_uuid, "BAnchor");
    b_anchor.set(&Transform::from_xyz(24.0, 0.0, 0.0)).unwrap();
    doc_b.entities.push(b_anchor);

    let mut doc_c = SceneDocument::new(scene_c.to_string().parse().unwrap());
    let mut c_anchor = SceneEntity::new(c_anchor_uuid, "CAnchor");
    c_anchor.set(&Transform::from_xyz(24.0, 0.0, 24.0)).unwrap();
    doc_c.entities.push(c_anchor);

    let mut app = base_app(build_source(vec![
        (scene_a, doc_a),
        (scene_b, doc_b),
        (scene_c, doc_c),
    ]));
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);
    let region_c = RegionId::new(scene_c, [1, 0, 1]);
    let placement = PersistentPlacementId::new(region_a, npc_uuid);

    {
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        for s in [scene_a, scene_b, scene_c] {
            nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, s).unwrap();
        }
    }

    let (inst_a, inst_b, inst_c) = {
        let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
        (
            m.load_region_scene(region_a),
            m.load_region_scene(region_b),
            m.load_region_scene(region_c),
        )
    };
    until(&mut app, |app| {
        let m = app.world().resource::<SceneManager>();
        (m.state(inst_a) == Some(&SceneLoadState::Ready)
            && m.state(inst_b) == Some(&SceneLoadState::Ready)
            && m.state(inst_c) == Some(&SceneLoadState::Ready))
        .then_some(())
    });

    // Record exact world pose of NPC under non-identity scaled+rotated parent before migration.
    app.update_with_delta(Duration::ZERO).unwrap();
    let (npc_entity, sword_entity, expected_world_pos, expected_world_scale) = {
        let world = app.world_mut().unwrap();
        let entities = world.resource::<SceneManager>().entities(inst_a).unwrap();
        let npc_e = entities[&npc_uuid];
        let sword_e = entities[&sword_uuid];
        let g = *world.get::<GlobalTransform>(npc_e).unwrap();
        let (scale, _, pos) = g.affine().to_scale_rotation_translation();
        world
            .resource_mut::<PartitionChunkLedger>()
            .record_region_mutated(region_a, npc_uuid, "quest", "started");
        (npc_e, sword_e, pos, scale)
    };

    // 1. Reject migrating into a Retiring target!
    {
        let world = app.world_mut().unwrap();
        let inst_retiring = world
            .resource_mut::<SceneManager>()
            .load_region_scene(RegionId::new(scene_c, [9, 9, 9]));
        // Not ready yet -> must reject!
        assert!(matches!(
            SceneManager::migrate_entity_ownership(
                world,
                npc_entity,
                MigrationTarget::Scene(inst_retiring)
            ),
            Err(SceneError::InvalidMigrationTarget { instance }) if instance == inst_retiring
        ));
        world
            .resource_mut::<SceneManager>()
            .despawn_scene(inst_retiring);
    }

    // 2. Migrate A -> B preserving world pose, child sword subtree, and mutated quest state!
    let receipt_ab = SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc_entity,
        MigrationTarget::Scene(inst_b),
    )
    .unwrap();
    assert_eq!(receipt_ab.root, npc_entity);
    assert_eq!(receipt_ab.placement, Some(placement));
    assert!(receipt_ab.migrated_entities.contains(&npc_entity));
    assert!(receipt_ab.migrated_entities.contains(&sword_entity));

    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let world = app.world_mut().unwrap();
        assert!(world.get::<ChildOf>(npc_entity).is_none());
        assert_eq!(
            world.get::<ChildOf>(sword_entity).map(ChildOf::parent),
            Some(npc_entity)
        );
        assert_eq!(
            world.get::<SceneMember>(npc_entity),
            Some(&SceneMember(inst_b))
        );
        assert_eq!(
            world.get::<SceneMember>(sword_entity),
            Some(&SceneMember(inst_b))
        );
        assert_eq!(
            world.get::<PersistentPlacement>(npc_entity),
            Some(&PersistentPlacement(placement))
        );
        let t = world.get::<Transform>(npc_entity).unwrap();
        assert!(
            t.translation.abs_diff_eq(expected_world_pos, 1e-3),
            "expected preserved world translation {expected_world_pos:?}, got {:?}",
            t.translation
        );
        assert!(
            t.scale.abs_diff_eq(expected_world_scale, 1e-3),
            "expected preserved world scale {expected_world_scale:?}, got {:?}",
            t.scale
        );
        // Mutate again while in B.
        world
            .resource_mut::<PartitionChunkLedger>()
            .record_placement_mutated(placement, "quest", "in_b");
    }

    // 3. Multi-hop B -> C -> return to A!
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc_entity,
        MigrationTarget::Scene(inst_c),
    )
    .unwrap();
    assert!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .inbound_record(region_b, placement)
            .is_none()
    );
    assert!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .inbound_record(region_c, placement)
            .is_some()
    );

    // Move NPC while in C, then migrate back C -> A!
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(npc_entity)
        .unwrap()
        .translation = Vec3::new(7.5, 4.0, -2.5);
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc_entity,
        MigrationTarget::Scene(inst_a),
    )
    .unwrap();
    assert!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .inbound_record(region_c, placement)
            .is_none()
    );

    // Unload A and reload A -> NPC + Sword restore ONCE at (7.5, 4.0, -2.5) with "quest"=="in_b"!
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst_a);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(inst_a)
            .is_none()
            .then_some(())
    });
    let inst_a2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst_a2) == Some(&SceneLoadState::Ready))
            .then_some(())
    });
    let npc_returned = {
        let world = app.world();
        let count_npc = world
            .iter_entities()
            .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(npc_uuid)))
            .count();
        assert_eq!(
            count_npc, 1,
            "returning NPC to home region A must spawn ONCE"
        );
        let count_sword = world
            .iter_entities()
            .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(sword_uuid)))
            .count();
        assert_eq!(count_sword, 1, "child Sword must also spawn ONCE");
        let e = world
            .resource::<PartitionChunkLedger>()
            .live_placement_entity(placement)
            .unwrap();
        let t = world.get::<Transform>(e).unwrap();
        assert!(t.translation.abs_diff_eq(Vec3::new(7.5, 4.0, -2.5), 1e-3));
        assert_eq!(
            world
                .get::<ChunkEntityPersistedState>(e)
                .unwrap()
                .state
                .get("quest")
                .map(String::as_str),
            Some("in_b")
        );
        assert_eq!(world.get::<Name>(e).unwrap().as_str(), "MerchantNpc");
        e
    };

    // 4. Destination-unloads-first: migrate A -> B, move to (30.0, 2.0, 1.0), unload B while A stays loaded!
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc_returned,
        MigrationTarget::Scene(inst_b),
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(npc_returned)
        .unwrap()
        .translation = Vec3::new(30.0, 2.0, 1.0);
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst_b);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(inst_b)
            .is_none()
            .then_some(())
    });
    // Reload B: NPC restores ONCE at (30.0, 2.0, 1.0)!
    let inst_b2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_b);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst_b2) == Some(&SceneLoadState::Ready))
            .then_some(())
    });
    let npc_in_b2 = app
        .world()
        .resource::<PartitionChunkLedger>()
        .live_placement_entity(placement)
        .unwrap();
    assert!(
        app.world()
            .get::<Transform>(npc_in_b2)
            .unwrap()
            .translation
            .abs_diff_eq(Vec3::new(30.0, 2.0, 1.0), 1e-3)
    );

    // 5. PersistentWorld ownership survives unloading ALL chunks!
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc_in_b2,
        MigrationTarget::PersistentWorld,
    )
    .unwrap();
    {
        let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
        m.despawn_scene(inst_a2);
        m.despawn_scene(inst_b2);
        m.despawn_scene(inst_c);
    }
    until(&mut app, |app| {
        let m = app.world().resource::<SceneManager>();
        (m.state(inst_a2).is_none() && m.state(inst_b2).is_none() && m.state(inst_c).is_none())
            .then_some(())
    });
    assert!(app.world().get_entity(npc_in_b2).is_ok());
    assert!(
        app.world()
            .resource::<SceneManager>()
            .is_persistent_world_entity(npc_in_b2)
    );
    assert_eq!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .entity_state(region_a, npc_uuid),
        Some(&nara_scene::ChunkEntityState::Migrated {
            destination: OwnershipTarget::PersistentWorld,
        })
    );

    // 6. PartitionTrackedEntity auto-migrates BEFORE unload evaluation in WorldPartitionPlugin!
    {
        let world = app.world_mut().unwrap();
        world.insert_resource(WorldPartitionGrid {
            cell_size: 16.0,
            load_radius: 1.0,
            unload_radius: 2.0,
            max_concurrent_preloads: 4,
            max_activations_per_frame: 4,
            cells: vec![
                WorldPartitionCell {
                    coord: [0, 0, 0],
                    scene: scene_a,
                    bounds: None,
                    priority: 0,
                },
                WorldPartitionCell {
                    coord: [1, 0, 0],
                    scene: scene_b,
                    bounds: None,
                    priority: 0,
                },
            ],
        });
    }
    let player = app
        .world_mut()
        .unwrap()
        .spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(8.0, 0.0, 0.0),
        ))
        .id();
    until(&mut app, |app| {
        let state = app.world().resource::<WorldPartitionState>();
        let inst = state.instance(scene_a)?;
        (app.world().resource::<SceneManager>().state(inst) == Some(&SceneLoadState::Ready))
            .then_some(inst)
    });
    let walker_entity = {
        let world = app.world_mut().unwrap();
        let inst = world
            .resource::<WorldPartitionState>()
            .instance(scene_a)
            .unwrap();
        let e = world.resource::<SceneManager>().entities(inst).unwrap()[&walker_uuid];
        world.entity_mut(e).insert(PartitionTrackedEntity {
            fallback_to_persistent_world: true,
        });
        // Walk near the seam so B loads too, then move walker + player deep into B so A unloads!
        world.get_mut::<Transform>(player).unwrap().translation.x = 15.5;
        e
    };
    let inst_b_stream = until(&mut app, |app| {
        let state = app.world().resource::<WorldPartitionState>();
        let inst = state.instance(scene_b)?;
        (app.world().resource::<SceneManager>().state(inst) == Some(&SceneLoadState::Ready))
            .then_some(inst)
    });
    {
        let world = app.world_mut().unwrap();
        world
            .get_mut::<Transform>(walker_entity)
            .unwrap()
            .translation
            .x = 24.0;
        world.get_mut::<Transform>(player).unwrap().translation.x = 24.0;
    }
    // Wait for A to unload while walker stays alive in B!
    until(&mut app, |app| {
        app.world()
            .resource::<WorldPartitionState>()
            .instance(scene_a)
            .is_none()
            .then_some(())
    });
    assert!(
        app.world().get_entity(walker_entity).is_ok(),
        "PartitionTrackedEntity must auto-migrate into B before A unloads!"
    );
    assert_eq!(
        app.world().get::<SceneMember>(walker_entity),
        Some(&SceneMember(inst_b_stream))
    );
}

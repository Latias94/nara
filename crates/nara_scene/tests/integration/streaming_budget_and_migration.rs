use std::{
    f32::consts::FRAC_PI_2,
    sync::Arc,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetPlugin, AssetProductRef,
    AssetServer, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak},
};
use nara_core::{AssetId, EntityUuid, IVec3, Quat, Vec3};
use nara_ecs::{ChildOf, Component, Messages, Resource};
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog, Schema};
use nara_scene::{
    ChunkEntityPersistedState, ChunkEntityState, ChunkEntityStateSnapshot, ChunkStateSnapshot,
    EntityIdentity, FloatingOrigin3d, MigratedInboundRecord, MigrationTarget, Name,
    OwnershipTarget, PartitionChunkLedger, PartitionEntityStateAppliers, PartitionLedgerSnapshot,
    PartitionTrackedEntity, PersistentPlacement, PersistentPlacementId, PersistentWorldMember,
    PrefabAsset, PrefabInstantiateOptions, RegionId, RegisterSceneComponent, SceneActivationGate,
    SceneActivationKey, SceneAsset, SceneChunkLifecycleEvent, SceneChunkLifecyclePhase, SceneError,
    SceneEvent, SceneLoadState, SceneManager, SceneMember, ScenePlugin, ScenePrePublishHooks,
    SceneWorkBudget, StreamingSource3d, WorldOriginOffset3d, WorldPartitionBounds3d,
    WorldPartitionCell, WorldPartitionCellSource, WorldPartitionGrid, WorldPartitionGridSource,
    WorldPartitionPlugin, WorldPartitionState, WorldPoint3d,
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    components::AnimationSource,
    cook::{cook_flattened_scene, cook_prefab},
    instantiate_prefab_asset_sync,
    spatial::{GlobalTransform, OriginExempt, SpatialPlugin, Transform},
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

#[derive(Component, Schema, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[require(OriginExempt, Transform)]
#[schema(crate = "nara_reflect", id = "test.w109b.ExemptBeacon", version = 1)]
struct ExemptBeacon {
    code: u32,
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
    schemas.push(ExemptBeacon::type_schema().unwrap());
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
    app.register_scene_component::<ExemptBeacon>().unwrap();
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
                    hlod_scene: None,
                    coord: [0, 0, 0],
                    scene: scene_a,
                    bounds: None,
                    priority: 0,
                },
                WorldPartitionCell {
                    hlod_scene: None,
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

// ---------------------------------------------------------------------------
// Wave 109 Audit B Regression Tests (B-P0-1 through B-P2-8)
// ---------------------------------------------------------------------------

#[test]
fn b_p0_1_retiring_source_migration_rejected_and_persistent_world_survives_retire_ticks() {
    let scene_a = asset_id(20);
    let scene_b = asset_id(21);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);

    let mut app = base_app(build_source(vec![
        (scene_a, multi_entity_doc(scene_a, 20, 4, 0.0)),
        (scene_b, multi_entity_doc(scene_b, 21, 2, 100.0)),
    ]));
    {
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_a).unwrap();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_b).unwrap();
        // Gate retirement so inst_a pauses in `unfinished_retirements`!
        world
            .resource_mut::<SceneActivationGate>()
            .register_retire_participant("test.retire.gate");
    }

    let (inst_a, inst_b) = {
        let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
        (m.load_region_scene(region_a), m.load_region_scene(region_b))
    };
    until(&mut app, |app| {
        let m = app.world().resource::<SceneManager>();
        (m.state(inst_a) == Some(&SceneLoadState::Ready)
            && m.state(inst_b) == Some(&SceneLoadState::Ready))
        .then_some(())
    });

    let (e1, e2, e3) = {
        let m = app.world().resource::<SceneManager>();
        let map = m.entities(inst_a).unwrap();
        (
            map[&entity_uuid(20, 1)],
            map[&entity_uuid(20, 2)],
            map[&entity_uuid(20, 3)],
        )
    };
    let gen_a = app
        .world()
        .resource::<SceneManager>()
        .generation(inst_a)
        .unwrap();

    // Migrate e1 to PersistentWorld BEFORE inst_a retires.
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        e1,
        MigrationTarget::PersistentWorld,
    )
    .unwrap();
    // Mark e3 as PartitionTrackedEntity in B's coordinates so auto_migrate_tracked_entities runs on it.
    {
        let world = app.world_mut().unwrap();
        world.entity_mut(e3).insert(PartitionTrackedEntity {
            fallback_to_persistent_world: true,
        });
        world.get_mut::<Transform>(e3).unwrap().translation.x = 24.0;
        world.insert_resource(WorldPartitionGrid {
            cell_size: 16.0,
            load_radius: 1.0,
            unload_radius: 2.0,
            max_concurrent_preloads: 4,
            max_activations_per_frame: 4,
            cells: vec![
                WorldPartitionCell {
                    hlod_scene: None,
                    coord: [0, 0, 0],
                    scene: scene_a,
                    bounds: None,
                    priority: 0,
                },
                WorldPartitionCell {
                    hlod_scene: None,
                    coord: [1, 0, 0],
                    scene: scene_b,
                    bounds: None,
                    priority: 0,
                },
            ],
        });
        // Start retiring inst_a with bounded despawn = 1 entity/step AND retire gate active!
        world.insert_resource(SceneWorkBudget::deterministic(64, 4096, 1));
        world.resource_mut::<SceneManager>().despawn_scene(inst_a);
    }

    // Tick 1: inst_a enters `unfinished_retirements` paused on SceneActivationGate!
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<SceneManager>()
            .state(inst_a)
            .is_some_and(SceneLoadState::is_retiring)
    );

    // Migrating e2 out of a gate-paused retiring scene MUST fail with MigrationSourceMissing!
    for target in [
        MigrationTarget::Scene(inst_b),
        MigrationTarget::PersistentWorld,
    ] {
        assert!(matches!(
            SceneManager::migrate_entity_ownership(app.world_mut().unwrap(), e2, target),
            Err(SceneError::MigrationSourceMissing { entity }) if entity == e2
        ));
    }
    // auto_migrate_tracked_entities must also have skipped e3 (still owned by inst_a, not moved!).
    assert_eq!(
        app.world().get::<SceneMember>(e3),
        Some(&SceneMember(inst_a))
    );
    assert!(
        !app.world()
            .resource::<SceneManager>()
            .is_persistent_world_entity(e3)
    );

    // Ack retire gate -> inst_a now despawns 1 entity/tick (still paused in unfinished_retirements!).
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneActivationGate>()
        .ack_retire(
            SceneActivationKey::new(region_a, inst_a, gen_a),
            "test.retire.gate",
        );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<SceneManager>()
            .state(inst_a)
            .is_some_and(SceneLoadState::is_retiring),
        "expected inst_a to pause mid-despawn under max_retire_entities_per_step=1"
    );
    // Any remaining surviving member of inst_a MUST STILL reject migration while budget-paused!
    let still_alive = [e2, e3]
        .into_iter()
        .find(|&e| app.world().get_entity(e).is_ok())
        .expect("at least one entity still alive under retire budget 1");
    assert!(matches!(
        SceneManager::migrate_entity_ownership(
            app.world_mut().unwrap(),
            still_alive,
            MigrationTarget::PersistentWorld,
        ),
        Err(SceneError::MigrationSourceMissing { entity }) if entity == still_alive
    ));

    // Finish retiring inst_a -> e1 (PersistentWorldMember) MUST survive every retirement tick!
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(inst_a)
            .is_none()
            .then_some(())
    });
    assert!(
        app.world().get_entity(e1).is_ok(),
        "PersistentWorldMember entity must survive all retiring ticks of its former scene"
    );
    assert!(app.world().get::<PersistentWorldMember>(e1).is_some());
    assert!(
        app.world()
            .resource::<SceneManager>()
            .is_persistent_world_entity(e1)
    );
}

#[test]
fn b_p0_2_and_b_p1_1_migrated_subtree_descendants_and_current_region_mutations_or_despawns() {
    let scene_a = asset_id(22);
    let scene_b = asset_id(23);
    let scene_c = asset_id(24);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);
    let region_c = RegionId::new(scene_c, [2, 0, 0]);

    let npc_uuid = entity_uuid(22, 1);
    let sword_uuid = entity_uuid(22, 2);
    let shield_uuid = entity_uuid(22, 3);
    let b_anchor = entity_uuid(23, 1);
    let c_anchor = entity_uuid(24, 1);

    let mut doc_a = SceneDocument::new(scene_a.to_string().parse().unwrap());
    let mut npc = SceneEntity::new(npc_uuid, "Knight");
    npc.set(&Transform::from_xyz(1.0, 0.0, 0.0)).unwrap();
    let mut sword = SceneEntity::new(sword_uuid, "Sword");
    sword.parent = Some(npc_uuid);
    sword.set(&Transform::from_xyz(0.5, 0.0, 0.0)).unwrap();
    let mut shield = SceneEntity::new(shield_uuid, "Shield");
    shield.parent = Some(npc_uuid);
    shield.set(&Transform::from_xyz(-0.5, 0.0, 0.0)).unwrap();
    doc_a.entities.extend([npc, sword, shield]);

    let mut doc_b = SceneDocument::new(scene_b.to_string().parse().unwrap());
    let mut b_ent = SceneEntity::new(b_anchor, "BAnchor");
    b_ent.set(&Transform::from_xyz(50.0, 0.0, 0.0)).unwrap();
    doc_b.entities.push(b_ent);

    let mut doc_c = SceneDocument::new(scene_c.to_string().parse().unwrap());
    let mut c_ent = SceneEntity::new(c_anchor, "CAnchor");
    c_ent.set(&Transform::from_xyz(100.0, 0.0, 0.0)).unwrap();
    doc_c.entities.push(c_ent);

    let mut app = base_app(build_source(vec![
        (scene_a, doc_a),
        (scene_b, doc_b),
        (scene_c, doc_c),
    ]));
    {
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        for s in [scene_a, scene_b, scene_c] {
            nara_asset::load_asset_sync::<SceneAsset>(world, s).unwrap();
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

    let (npc_e, shield_e) = {
        let entities = app
            .world()
            .resource::<SceneManager>()
            .entities(inst_a)
            .unwrap();
        (entities[&npc_uuid], entities[&shield_uuid])
    };

    // Migrate NPC + Sword + Shield A -> B.
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc_e,
        MigrationTarget::Scene(inst_b),
    )
    .unwrap();

    // Verify descendant active_placements & live_entities moved from A -> B!
    {
        let ledger = app.world().resource::<PartitionChunkLedger>();
        let sword_active = ledger
            .active_placement(PersistentPlacementId::new(region_a, sword_uuid))
            .expect("Sword active_placement must track migrated descendant");
        assert_eq!(sword_active.owner, OwnershipTarget::Region(region_b));
        assert!(ledger.live_entity(region_a, sword_uuid).is_none());
        assert!(ledger.live_entity(region_b, sword_uuid).is_some());
    }

    // Mutate NPC using CURRENT region_b (not home_region region_a!) and despawn Sword using region_b!
    {
        let world = app.world_mut().unwrap();
        world.resource_scope(|world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
            let rev = ledger.record_region_mutated_in_world(world, region_b, npc_uuid, "hp", "77");
            assert_eq!(rev, 1);
            assert!(ledger.despawn_and_record_region(world, region_b, sword_uuid));
        });
    }
    // Verify mutation went to home placement / inbound record (NOT corrupting region_b persisted_entities!).
    assert!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .entity_state(region_b, npc_uuid)
            .is_none()
    );
    assert_eq!(
        app.world()
            .get::<ChunkEntityPersistedState>(npc_e)
            .unwrap()
            .state
            .get("hp")
            .map(String::as_str),
        Some("77")
    );

    // Independently migrate Shield B -> C!
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        shield_e,
        MigrationTarget::Scene(inst_c),
    )
    .unwrap();

    // Unload & reload B -> NPC restores with hp=="77", WITHOUT Sword and WITHOUT duplicating Shield!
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
    let inst_b2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_b);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst_b2) == Some(&SceneLoadState::Ready))
            .then_some(())
    });
    {
        let world = app.world();
        let npc_b2 = world
            .resource::<PartitionChunkLedger>()
            .live_placement_entity(PersistentPlacementId::new(region_a, npc_uuid))
            .unwrap();
        assert_eq!(
            world
                .get::<ChunkEntityPersistedState>(npc_b2)
                .unwrap()
                .state
                .get("hp")
                .map(String::as_str),
            Some("77")
        );
        assert_eq!(
            world
                .iter_entities()
                .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(sword_uuid)))
                .count(),
            0,
            "despawned Sword must not resurrect on reload of B"
        );
        assert_eq!(
            world
                .iter_entities()
                .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(shield_uuid)))
                .count(),
            1,
            "independently migrated Shield must remain once in C and not duplicate in B"
        );
    }

    // Now despawn NPC using CURRENT region_b (not region_a!), reload B -> NPC must NEVER resurrect!
    {
        let world = app.world_mut().unwrap();
        world.resource_scope(|world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
            assert!(ledger.despawn_and_record_region(world, region_b, npc_uuid));
        });
    }
    assert!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .inbound_record(region_b, PersistentPlacementId::new(region_a, npc_uuid))
            .is_none()
    );
    assert_eq!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .entity_state(region_a, npc_uuid),
        Some(&ChunkEntityState::Despawned)
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst_b2);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(inst_b2)
            .is_none()
            .then_some(())
    });
    let inst_b3 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_b);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst_b3) == Some(&SceneLoadState::Ready))
            .then_some(())
    });
    assert_eq!(
        app.world()
            .iter_entities()
            .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(npc_uuid)))
            .count(),
        0,
        "despawning migrated NPC via current region_b must permanently suppress it on reload"
    );
}

#[test]
fn b_p1_2_inbound_template_failure_and_missing_entity_fail_cleanly_without_hanging() {
    let scene_a = asset_id(25);
    let scene_b = asset_id(26);
    let missing_scene = asset_id(27);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);
    let region_missing = RegionId::new(missing_scene, [2, 0, 0]);
    let bogus_entity = entity_uuid(25, 99);

    // Case 1: Template scene does not exist in asset source -> must transition to Failed, not hang!
    {
        let mut app = base_app(build_source(vec![(
            scene_b,
            multi_entity_doc(scene_b, 26, 1, 0.0),
        )]));
        let placement = PersistentPlacementId::new(region_missing, entity_uuid(27, 1));
        let snapshot = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions: vec![
                ChunkStateSnapshot {
                    region: region_missing,
                    visit_count: 1,
                    entities: vec![ChunkEntityStateSnapshot {
                        entity: entity_uuid(27, 1),
                        state: ChunkEntityState::Migrated {
                            destination: OwnershipTarget::Region(region_b),
                        },
                    }],
                    inbound: Vec::new(),
                },
                ChunkStateSnapshot {
                    region: region_b,
                    visit_count: 1,
                    entities: Vec::new(),
                    inbound: vec![MigratedInboundRecord {
                        placement,
                        template_scene: missing_scene,
                        template_entity: entity_uuid(27, 1),
                        absolute_translation: WorldPoint3d::new(1.0, 2.0, 3.0),
                        rotation: Quat::IDENTITY,
                        scale: Vec3::ONE,
                        persisted_state: None,
                    }],
                },
            ],
            persistent_world: Vec::new(),
        };
        app.world_mut()
            .unwrap()
            .insert_resource(PartitionChunkLedger::try_from_snapshot(snapshot).unwrap());
        let inst_b = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .load_region_scene(region_b);
        until(&mut app, |app| {
            app.world()
                .resource::<SceneManager>()
                .state(inst_b)
                .is_some_and(SceneLoadState::is_failed)
                .then_some(())
        });
    }

    // Case 2: Template scene exists, but record.template_entity is missing -> ValidationFailed!
    {
        let mut app = base_app(build_source(vec![
            (scene_a, multi_entity_doc(scene_a, 25, 1, 0.0)),
            (scene_b, multi_entity_doc(scene_b, 26, 1, 10.0)),
        ]));
        let placement = PersistentPlacementId::new(region_a, bogus_entity);
        let snapshot = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions: vec![
                ChunkStateSnapshot {
                    region: region_a,
                    visit_count: 1,
                    entities: vec![ChunkEntityStateSnapshot {
                        entity: bogus_entity,
                        state: ChunkEntityState::Migrated {
                            destination: OwnershipTarget::Region(region_b),
                        },
                    }],
                    inbound: Vec::new(),
                },
                ChunkStateSnapshot {
                    region: region_b,
                    visit_count: 1,
                    entities: Vec::new(),
                    inbound: vec![MigratedInboundRecord {
                        placement,
                        template_scene: scene_a,
                        template_entity: bogus_entity,
                        absolute_translation: WorldPoint3d::new(1.0, 2.0, 3.0),
                        rotation: Quat::IDENTITY,
                        scale: Vec3::ONE,
                        persisted_state: None,
                    }],
                },
            ],
            persistent_world: Vec::new(),
        };
        app.world_mut()
            .unwrap()
            .insert_resource(PartitionChunkLedger::try_from_snapshot(snapshot).unwrap());
        let inst_b = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .load_region_scene(region_b);
        let message = until(&mut app, |app| {
            match app.world().resource::<SceneManager>().state(inst_b) {
                Some(SceneLoadState::Failed(msg)) => Some(msg.clone()),
                _ => None,
            }
        });
        assert!(
            message.contains("missing template entity"),
            "expected missing template entity validation failure, got {message}"
        );
    }
}

#[test]
fn b_p1_3_max_step_time_bounds_first_preparing_scene_and_bounded_retirement() {
    let scene_a = asset_id(28);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let mut app = base_app(build_source(vec![(
        scene_a,
        multi_entity_doc(scene_a, 28, 6, 0.0),
    )]));
    {
        let world = app.world_mut().unwrap();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_a).unwrap();
        // Huge column/row/retire counts, but max_step_time = ZERO (non-deterministic)!
        world.insert_resource(SceneWorkBudget {
            max_decode_columns_per_step: 64,
            max_decode_rows_per_step: 8_192,
            max_retire_entities_per_step: usize::MAX,
            max_step_time: Some(Duration::ZERO),
            deterministic: false,
        });
    }

    // Tick 1: first preparing scene must stop after 1 row instead of decoding the entire scene!
    let inst = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        matches!(
            app.world().resource::<SceneManager>().state(inst),
            Some(SceneLoadState::Preparing {
                decoded_rows: 1,
                ..
            })
        ),
        "max_step_time must cap the very first preparing scene after 1 row, got {:?}",
        app.world().resource::<SceneManager>().state(inst)
    );

    // Finish loading with unlimited budget, then re-enable max_step_time=ZERO for bounded retirement.
    app.world_mut()
        .unwrap()
        .insert_resource(SceneWorkBudget::unlimited());
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst) == Some(&SceneLoadState::Ready))
            .then_some(())
    });

    {
        let world = app.world_mut().unwrap();
        world.insert_resource(SceneWorkBudget {
            max_decode_columns_per_step: 64,
            max_decode_rows_per_step: 8_192,
            max_retire_entities_per_step: usize::MAX,
            max_step_time: Some(Duration::ZERO),
            deterministic: false,
        });
        world.resource_mut::<SceneManager>().despawn_scene(inst);
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        matches!(
            app.world().resource::<SceneManager>().state(inst),
            Some(SceneLoadState::Retiring {
                remaining: 5,
                total: 6
            })
        ),
        "max_step_time must pause despawn_members_bounded after 1 entity, got {:?}",
        app.world().resource::<SceneManager>().state(inst)
    );
}

#[test]
fn b_p1_4_cancelling_during_staging_hooks_emits_only_cancelled_never_retiring_unloaded_or_failed() {
    #[derive(Resource)]
    struct CancelInOnAdd(bool);

    for via_pre_publish_hook in [false, true] {
        let scene_a = asset_id(29);
        let region_a = RegionId::new(scene_a, [0, 0, 0]);
        let mut app = base_app(build_source(vec![(
            scene_a,
            multi_entity_doc(scene_a, 29, 3, 0.0),
        )]));
        {
            let world = app.world_mut().unwrap();
            nara_asset::load_asset_sync::<SceneAsset>(world, scene_a).unwrap();
            if via_pre_publish_hook {
                world.resource_mut::<ScenePrePublishHooks>().register(
                    "cancel_in_hook",
                    |world, ctx, _| {
                        world
                            .resource_mut::<SceneManager>()
                            .despawn_scene(ctx.instance);
                        Ok(())
                    },
                );
            } else {
                world.insert_resource(CancelInOnAdd(true));
                world
                    .register_component_hooks::<NpcTag>()
                    .on_add(|mut world, ctx| {
                        if world
                            .get_resource::<CancelInOnAdd>()
                            .is_some_and(|flag| flag.0)
                            && let Some(&SceneMember(inst)) = world.get::<SceneMember>(ctx.entity)
                        {
                            world.commands().queue(move |world: &mut nara_ecs::World| {
                                world.resource_mut::<SceneManager>().despawn_scene(inst);
                            });
                        }
                    });
            }
        }

        let mut lc_cursor = app
            .world()
            .resource::<Messages<SceneChunkLifecycleEvent>>()
            .get_cursor_current();
        let mut se_cursor = app
            .world()
            .resource::<Messages<SceneEvent>>()
            .get_cursor_current();

        let inst = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .load_region_scene(region_a);
        app.update_with_delta(Duration::ZERO).unwrap();

        let world = app.world();
        assert_eq!(
            world.resource::<SceneManager>().state(inst),
            None,
            "via_pre_publish_hook={via_pre_publish_hook}: cancelled scene must be removed"
        );
        assert_eq!(
            world
                .iter_entities()
                .filter(|e| e.get::<SceneMember>() == Some(&SceneMember(inst)))
                .count(),
            0,
            "via_pre_publish_hook={via_pre_publish_hook}: zero staged entities may leak"
        );

        let phases: Vec<SceneChunkLifecyclePhase> = lc_cursor
            .read(world.resource())
            .filter(|e| e.instance == inst)
            .map(|e| e.phase)
            .collect();
        assert_eq!(
            phases,
            vec![
                SceneChunkLifecyclePhase::PrePublish,
                SceneChunkLifecyclePhase::Cancelled
            ],
            "via_pre_publish_hook={via_pre_publish_hook}: expected ONLY [PrePublish, Cancelled], got {phases:?}"
        );
        let scene_events: Vec<SceneEvent> = se_cursor
            .read(world.resource())
            .filter(|e| match e {
                SceneEvent::Ready { instance, .. }
                | SceneEvent::Unloaded { instance, .. }
                | SceneEvent::Failed { instance, .. } => *instance == inst,
            })
            .cloned()
            .collect();
        assert!(
            scene_events.is_empty(),
            "via_pre_publish_hook={via_pre_publish_hook}: unpublished cancelled scene must emit zero SceneEvents, got {scene_events:?}"
        );
    }
}

#[test]
fn b_p1_5_persistent_world_despawn_pruning_non_region_leases_and_ledger_spawn_rollback() {
    let scene_a = asset_id(30);
    let scene_non_region = asset_id(31);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let npc_uuid = entity_uuid(30, 1);
    let non_region_uuid = entity_uuid(31, 1);

    let mut doc_a = SceneDocument::new(scene_a.to_string().parse().unwrap());
    let mut npc = SceneEntity::new(npc_uuid, "DoorCarrier");
    npc.set(&Transform::from_xyz(5.0, 1.0, 0.0)).unwrap();
    npc.set(&DoorState { open: false }).unwrap();
    doc_a.entities.push(npc);

    let mut app = base_app(build_source(vec![
        (scene_a, doc_a),
        (
            scene_non_region,
            multi_entity_doc(scene_non_region, 31, 1, 0.0),
        ),
    ]));
    {
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_a).unwrap();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_non_region).unwrap();
    }

    // 1. Non-region additive scene (`load_scene`) entity migrated to PersistentWorld retains lease!
    let inst_nr = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_scene(scene_non_region);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst_nr) == Some(&SceneLoadState::Ready))
            .then_some(())
    });
    let nr_entity = app
        .world()
        .resource::<SceneManager>()
        .entities(inst_nr)
        .unwrap()[&non_region_uuid];
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        nr_entity,
        MigrationTarget::PersistentWorld,
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst_nr);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(inst_nr)
            .is_none()
            .then_some(())
    });
    assert!(app.world().get_entity(nr_entity).is_ok());
    assert!(
        app.world()
            .resource::<SceneManager>()
            .is_persistent_world_entity(nr_entity)
    );
    assert!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(scene_non_region)),
        "non-region PersistentWorld entity must retain its scene lease after source scene unloads"
    );

    // 2. Direct world.despawn(entity) immediately prunes SceneManager::persistent_world & drops lease!
    assert!(app.world_mut().unwrap().despawn(nr_entity));
    assert!(
        !app.world()
            .resource::<SceneManager>()
            .is_persistent_world_entity(nr_entity),
        "despawning a PersistentWorld entity must prune SceneManager::persistent_world"
    );
    assert!(
        !app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(scene_non_region)),
        "despawning a PersistentWorld entity must drop its asset lease"
    );

    // 3. spawn_persistent_world_from_ledger rolls back spawned entities on applier error,
    //    and succeeds cleanly when applier passes while leasing dependencies!
    let placement = PersistentPlacementId::new(region_a, npc_uuid);
    let inst_a = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst_a) == Some(&SceneLoadState::Ready))
            .then_some(())
    });
    let npc_e = app
        .world()
        .resource::<SceneManager>()
        .entities(inst_a)
        .unwrap()[&npc_uuid];
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc_e,
        MigrationTarget::PersistentWorld,
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PartitionChunkLedger>()
        .record_placement_mutated(placement, "open", "bad");
    let snap = app.world().resource::<PartitionChunkLedger>().snapshot();

    // Fresh world with failing applier -> spawn_persistent_world_from_ledger must roll back completely!
    let mut fresh = base_app(build_source(vec![(scene_a, {
        let mut doc = SceneDocument::new(scene_a.to_string().parse().unwrap());
        let mut ent = SceneEntity::new(npc_uuid, "DoorCarrier");
        ent.set(&Transform::from_xyz(5.0, 1.0, 0.0)).unwrap();
        ent.set(&DoorState { open: false }).unwrap();
        doc.entities.push(ent);
        doc
    })]));
    {
        let world = fresh.world_mut().unwrap();
        world.insert_resource(PartitionChunkLedger::try_from_snapshot(snap.clone()).unwrap());
        world
            .resource_mut::<PartitionEntityStateAppliers>()
            .register_component::<DoorState>("strict_door", |door, ctx| {
                match ctx.state.get("open").map(String::as_str) {
                    Some("true") => {
                        door.open = true;
                        Ok(())
                    }
                    Some("bad") => Err("bad state".into()),
                    _ => Ok(()),
                }
            });
    }
    let err = SceneManager::spawn_persistent_world_from_ledger(fresh.world_mut().unwrap())
        .expect_err("failing applier must fail spawn_persistent_world_from_ledger");
    assert!(matches!(err, SceneError::ValidationFailed { .. }));
    assert_eq!(
        fresh
            .world()
            .iter_entities()
            .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(npc_uuid)))
            .count(),
        0,
        "failed spawn_persistent_world_from_ledger must roll back and despawn all spawned entities"
    );
    assert!(
        fresh
            .world()
            .resource::<PartitionChunkLedger>()
            .active_placement(placement)
            .is_none()
    );
    assert!(
        !fresh
            .world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(scene_a)),
        "rolled-back spawn_persistent_world_from_ledger must not leak asset leases"
    );

    // Now fix persisted state to "true" and verify spawn succeeds and leases scene_a!
    fresh
        .world_mut()
        .unwrap()
        .resource_mut::<PartitionChunkLedger>()
        .record_placement_mutated(placement, "open", "true");
    let spawned =
        SceneManager::spawn_persistent_world_from_ledger(fresh.world_mut().unwrap()).unwrap();
    assert_eq!(spawned.len(), 1);
    let live_root = spawned[0].1;
    assert!(fresh.world().get::<DoorState>(live_root).unwrap().open);
    assert!(
        fresh
            .world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(scene_a))
    );
}

#[test]
fn b_p1_6_inbound_uuid_collision_with_authored_entity_fails_before_spawn() {
    let scene_a = asset_id(32);
    let scene_b = asset_id(33);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);
    let shared_uuid = entity_uuid(32, 1);

    let mut doc_a = SceneDocument::new(scene_a.to_string().parse().unwrap());
    let mut ent_a = SceneEntity::new(shared_uuid, "FromA");
    ent_a.set(&Transform::from_xyz(1.0, 0.0, 0.0)).unwrap();
    doc_a.entities.push(ent_a);

    // Region B ALSO authors a surviving entity with the exact same UUID!
    let mut doc_b = SceneDocument::new(scene_b.to_string().parse().unwrap());
    let mut ent_b = SceneEntity::new(shared_uuid, "AuthoredInB");
    ent_b.set(&Transform::from_xyz(10.0, 0.0, 0.0)).unwrap();
    doc_b.entities.push(ent_b);

    let snapshot = PartitionLedgerSnapshot {
        version: PartitionLedgerSnapshot::CURRENT_VERSION,
        regions: vec![
            ChunkStateSnapshot {
                region: region_a,
                visit_count: 1,
                entities: vec![ChunkEntityStateSnapshot {
                    entity: shared_uuid,
                    state: ChunkEntityState::Migrated {
                        destination: OwnershipTarget::Region(region_b),
                    },
                }],
                inbound: Vec::new(),
            },
            ChunkStateSnapshot {
                region: region_b,
                visit_count: 0,
                entities: Vec::new(),
                inbound: vec![MigratedInboundRecord {
                    placement: PersistentPlacementId::new(region_a, shared_uuid),
                    template_scene: scene_a,
                    template_entity: shared_uuid,
                    absolute_translation: WorldPoint3d::new(15.0, 0.0, 0.0),
                    rotation: Quat::IDENTITY,
                    scale: Vec3::ONE,
                    persisted_state: None,
                }],
            },
        ],
        persistent_world: Vec::new(),
    };

    let mut app = base_app(build_source(vec![(scene_a, doc_a), (scene_b, doc_b)]));
    app.world_mut()
        .unwrap()
        .insert_resource(PartitionChunkLedger::try_from_snapshot(snapshot).unwrap());
    let inst_b = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_b);
    let msg = until(&mut app, |app| {
        match app.world().resource::<SceneManager>().state(inst_b) {
            Some(SceneLoadState::Failed(msg)) => Some(msg.clone()),
            _ => None,
        }
    });
    assert!(
        msg.contains("conflicts with an existing entity"),
        "expected MigrationUuidConflict, got {msg}"
    );
    assert_eq!(
        app.world()
            .iter_entities()
            .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(shared_uuid)))
            .count(),
        0,
        "UUID collision must fail BEFORE spawning any entities"
    );
    assert_eq!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .chunk_visit_count(region_b),
        0
    );
}

#[test]
fn b_p2_2_and_b_p2_3_inbound_required_origin_exempt_non_spatial_and_childof_world_pose() {
    let scene_a = asset_id(34);
    let scene_b = asset_id(35);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);

    let non_spatial_uuid = entity_uuid(34, 1);
    let beacon_uuid = entity_uuid(34, 2);
    let walker_uuid = entity_uuid(34, 3);
    let b_parent_uuid = entity_uuid(35, 1);

    let mut doc_a = SceneDocument::new(scene_a.to_string().parse().unwrap());
    // Purely non-spatial entity (no Transform!).
    let mut non_spatial = SceneEntity::new(non_spatial_uuid, "QuestData");
    non_spatial.set(&NpcTag { tier: 42 }).unwrap();
    // ExemptBeacon requires BOTH OriginExempt and Transform via #[require(OriginExempt, Transform)]
    // WITHOUT storing an explicit OriginExempt column!
    let mut beacon = SceneEntity::new(beacon_uuid, "SkyBeacon");
    beacon.set(&ExemptBeacon { code: 7 }).unwrap();
    beacon.set(&Transform::from_xyz(50.0, 60.0, 70.0)).unwrap();
    // Spatial walker we'll attach under b_parent inside region B!
    let mut walker = SceneEntity::new(walker_uuid, "Rider");
    walker.set(&Transform::from_xyz(1.0, 2.0, 3.0)).unwrap();
    doc_a.entities.extend([non_spatial, beacon, walker]);

    let mut doc_b = SceneDocument::new(scene_b.to_string().parse().unwrap());
    let mut b_parent = SceneEntity::new(b_parent_uuid, "MovingShip");
    b_parent
        .set(&Transform::from_xyz(100.0, 20.0, -40.0))
        .unwrap();
    doc_b.entities.push(b_parent);

    let mut app = base_app(build_source(vec![(scene_a, doc_a), (scene_b, doc_b)]));
    {
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        // Set a large WorldOriginOffset3d so exempt vs movable math is unmistakable!
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: [10_000.0, 0.0, -5_000.0],
            generation: 1,
            ..Default::default()
        });
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_a).unwrap();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_b).unwrap();
    }

    let (inst_a, inst_b) = {
        let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
        (m.load_region_scene(region_a), m.load_region_scene(region_b))
    };
    until(&mut app, |app| {
        let m = app.world().resource::<SceneManager>();
        (m.state(inst_a) == Some(&SceneLoadState::Ready)
            && m.state(inst_b) == Some(&SceneLoadState::Ready))
        .then_some(())
    });

    let (non_spatial_e, beacon_e, walker_e, b_parent_e) = {
        let m = app.world().resource::<SceneManager>();
        let ma = m.entities(inst_a).unwrap();
        let mb = m.entities(inst_b).unwrap();
        (
            ma[&non_spatial_uuid],
            ma[&beacon_uuid],
            ma[&walker_uuid],
            mb[&b_parent_uuid],
        )
    };
    assert!(app.world().get::<Transform>(non_spatial_e).is_none());
    assert!(app.world().get::<OriginExempt>(beacon_e).is_some());

    // Migrate non_spatial and beacon A -> B.
    for e in [non_spatial_e, beacon_e] {
        SceneManager::migrate_entity_ownership(
            app.world_mut().unwrap(),
            e,
            MigrationTarget::Scene(inst_b),
        )
        .unwrap();
    }

    // Attach walker under b_parent (which is ALREADY in inst_b!) BEFORE migrating walker A -> B,
    // so `needs_detach == false` and ChildOf remains during migration (tests B-P2-3 in migrate.rs!),
    // AND ALSO tests refresh_live_poses & on_region_retiring with ChildOf present!
    {
        let world = app.world_mut().unwrap();
        world
            .entity_mut(walker_e)
            .insert((ChildOf(b_parent_e), Transform::from_xyz(5.0, 3.0, 1.0)));
    }
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        walker_e,
        MigrationTarget::Scene(inst_b),
    )
    .unwrap();
    // Move walker locally under b_parent and run refresh_live_poses BEFORE unload!
    // b_parent local translation is (100 - 10_000, 20, -40 - (-5_000)) = (-9900, 20, 4960),
    // so world pos of b_parent is (100, 20, -40); plus walker local (6, 4, 2) => world (106, 24, -38)!
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(walker_e)
        .unwrap()
        .translation = Vec3::new(6.0, 4.0, 2.0);
    app.world_mut().unwrap().resource_scope(
        |world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
            ledger.refresh_live_poses(world);
        },
    );
    let walker_placement = PersistentPlacementId::new(region_a, walker_uuid);
    let refreshed = app
        .world()
        .resource::<PartitionChunkLedger>()
        .inbound_record(region_b, walker_placement)
        .unwrap()
        .absolute_translation;
    assert!(
        (refreshed.x - 106.0).abs() < 1e-2
            && (refreshed.y - 24.0).abs() < 1e-2
            && (refreshed.z - (-38.0)).abs() < 1e-2,
        "refresh_live_poses must extract ancestor-composed world pose (106, 24, -38), got {refreshed:?}"
    );

    // Unload & reload B -> verify B-P2-2 (non-spatial stays Transform-free; required OriginExempt
    // stays unshifted at (50, 60, 70)) AND B-P2-3 (ChildOf walker restores at world (106, 24, -38))!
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
    let inst_b2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_b);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst_b2) == Some(&SceneLoadState::Ready))
            .then_some(())
    });

    let world = app.world();
    let ledger = world.resource::<PartitionChunkLedger>();
    let ns_restored = ledger
        .live_placement_entity(PersistentPlacementId::new(region_a, non_spatial_uuid))
        .unwrap();
    assert!(
        world.get::<Transform>(ns_restored).is_none(),
        "non-spatial migrated entity must NOT synthesize a Transform on inbound reload"
    );

    let beacon_restored = ledger
        .live_placement_entity(PersistentPlacementId::new(region_a, beacon_uuid))
        .unwrap();
    let beacon_t = world.get::<Transform>(beacon_restored).unwrap();
    assert!(
        beacon_t
            .translation
            .abs_diff_eq(Vec3::new(50.0, 60.0, 70.0), 1e-3),
        "component with #[require(OriginExempt)] must stay unshifted at (50, 60, 70), got {:?}",
        beacon_t.translation
    );

    let walker_restored = ledger.live_placement_entity(walker_placement).unwrap();
    let origin = *world.resource::<WorldOriginOffset3d>();
    let walker_world =
        origin.local_to_world_f64(world.get::<Transform>(walker_restored).unwrap().translation);
    assert!(
        (walker_world[0] - 106.0).abs() < 1e-2
            && (walker_world[1] - 24.0).abs() < 1e-2
            && (walker_world[2] - (-38.0)).abs() < 1e-2,
        "ChildOf migrated entity must restore at world pose (106, 24, -38), got {walker_world:?}"
    );
}

#[test]
fn b_p2_4_per_placement_lease_transfer_and_graph_revision_refresh() {
    let scene_a = asset_id(36);
    let scene_b = asset_id(37);
    let scene_c = asset_id(38);
    let direct_dep_id = asset_id(52);
    let direct_dep = AssetProductRef::primary(direct_dep_id);
    let dynamic_dep = AssetProductRef::primary(asset_id(39));
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);
    let region_c = RegionId::new(scene_c, [2, 0, 0]);

    let schemas = catalog();
    let bytes_a = cook_flattened_scene(&multi_entity_doc(scene_a, 36, 1, 0.0), &schemas)
        .unwrap()
        .bytes;
    let bytes_b = cook_flattened_scene(&multi_entity_doc(scene_b, 37, 1, 10.0), &schemas)
        .unwrap()
        .bytes;
    let bytes_c = cook_flattened_scene(&multi_entity_doc(scene_c, 38, 1, 20.0), &schemas)
        .unwrap()
        .bytes;
    let source = RuntimeAssetSource::from_npak_archive(Arc::new(
        NpakArchive::from_bytes(
            encode_npak(&[
                NpakInput::new(
                    scene_a,
                    NpakEntryKind::Scene,
                    &bytes_a,
                    NpakCompression::None,
                ),
                NpakInput::new(
                    scene_b,
                    NpakEntryKind::Scene,
                    &bytes_b,
                    NpakCompression::None,
                ),
                NpakInput::new(
                    scene_c,
                    NpakEntryKind::Scene,
                    &bytes_c,
                    NpakCompression::None,
                ),
                NpakInput::new(
                    direct_dep_id,
                    NpakEntryKind::Scene,
                    &bytes_a,
                    NpakCompression::None,
                ),
            ])
            .unwrap(),
        )
        .unwrap(),
    ));
    let mut app = base_app(source);
    {
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        for s in [scene_a, scene_b, scene_c, direct_dep_id] {
            nara_asset::load_asset_sync::<SceneAsset>(world, s).unwrap();
        }
        // Register a direct dependency on scene_a AFTER loading its SceneAsset (whose loader
        // resets its recorded dependency edges) so SceneLease::refresh walks transitive edges
        // published on `direct_dep`!
        world.resource_mut::<AssetServer>().set_dependencies(
            AssetProductRef::primary(scene_a),
            [AssetDependencyEdge::new(
                direct_dep,
                Some(NpakEntryKind::Scene),
                AssetDependencyKind::Hard,
            )],
        );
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

    let npc = app
        .world()
        .resource::<SceneManager>()
        .entities(inst_a)
        .unwrap()[&entity_uuid(36, 1)];

    // Migrate A -> B -> C!
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc,
        MigrationTarget::Scene(inst_b),
    )
    .unwrap();
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc,
        MigrationTarget::Scene(inst_c),
    )
    .unwrap();

    // Unload A and B while C stays loaded:
    // - scene_a MUST remain leased (by C for the migrated NPC)
    // - scene_b MUST NOT be leased (C must NOT have cloned B's scene lease!)
    {
        let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
        m.despawn_scene(inst_a);
        m.despawn_scene(inst_b);
    }
    until(&mut app, |app| {
        let m = app.world().resource::<SceneManager>();
        (m.state(inst_a).is_none() && m.state(inst_b).is_none()).then_some(())
    });
    assert!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(scene_a)),
        "C must still lease scene_a for the migrated NPC"
    );
    assert!(
        !app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(scene_b)),
        "onward migration B -> C must NOT monotonically clone B's scene lease onto C"
    );

    // Add a new transitive dependency edge on direct_dep in AssetServer::dependency_graph() and tick:
    // refresh_scene_leases MUST refresh C's migrated lease AND later PersistentWorld leases!
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_dependencies(
            direct_dep,
            [AssetDependencyEdge::new(
                dynamic_dep,
                None,
                AssetDependencyKind::Hard,
            )],
        );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(dynamic_dep),
        "refresh_scene_leases must refresh migrated leases on scene instances"
    );

    // Move NPC to PersistentWorld, unload C, add another edge, and verify PersistentWorld lease refreshes!
    let dynamic_dep_2 = AssetProductRef::primary(asset_id(40));
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc,
        MigrationTarget::PersistentWorld,
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst_c);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(inst_c)
            .is_none()
            .then_some(())
    });
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_dependencies(
            direct_dep,
            [
                AssetDependencyEdge::new(dynamic_dep, None, AssetDependencyKind::Hard),
                AssetDependencyEdge::new(dynamic_dep_2, None, AssetDependencyKind::Hard),
            ],
        );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(dynamic_dep_2),
        "refresh_scene_leases must refresh PersistentWorld leases too"
    );

    // Finally, verify B didn't hold onto A's lease after B -> C by loading B2, migrating A->B2->C2,
    // unloading A & C2 while B2 stays loaded -> scene_a lease must drop!
    let inst_b2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_b);
    let inst_c2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_c);
    until(&mut app, |app| {
        let m = app.world().resource::<SceneManager>();
        (m.state(inst_b2) == Some(&SceneLoadState::Ready)
            && m.state(inst_c2) == Some(&SceneLoadState::Ready))
        .then_some(())
    });
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc,
        MigrationTarget::Scene(inst_b2),
    )
    .unwrap();
    SceneManager::migrate_entity_ownership(
        app.world_mut().unwrap(),
        npc,
        MigrationTarget::Scene(inst_c2),
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst_c2);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(inst_c2)
            .is_none()
            .then_some(())
    });
    assert!(
        !app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(scene_a)),
        "after onward migration B2 -> C2 and unloading C2, B2 must NOT retain scene_a's lease"
    );
}

fn load_ready_region(app: &mut App, region: RegionId) -> SceneActivationKey {
    let instance = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region);
    until(app, |app| {
        let manager = app.world().resource::<SceneManager>();
        (manager.state(instance) == Some(&SceneLoadState::Ready)).then(|| {
            SceneActivationKey::new(region, instance, manager.generation(instance).unwrap())
        })
    })
}

fn late_ledger_app() -> App {
    let scene = asset_id(41);
    let mut app = base_app(build_source(vec![(
        scene,
        multi_entity_doc(scene, 41, 2, 0.0),
    )]));
    let world = app.world_mut().unwrap();
    world.remove_resource::<PartitionChunkLedger>();
    nara_asset::load_asset_sync::<SceneAsset>(world, scene).unwrap();
    app
}

fn assert_region_bindings(app: &App, key: SceneActivationKey) {
    let world = app.world();
    let ledger = world.resource::<PartitionChunkLedger>();
    let manager = world.resource::<SceneManager>();
    assert_eq!(ledger.active_instance(key.region), Some(key.instance));
    assert_eq!(ledger.active_generation(key.region), Some(key.generation));
    assert_eq!(ledger.live_entity_count(key.region), 2);
    for slot in 1..=2 {
        let uuid = entity_uuid(41, slot);
        let entity = manager.entities(key.instance).unwrap()[&uuid];
        assert!(world.get_entity(entity).is_ok());
        assert_eq!(ledger.live_entity(key.region, uuid), Some(entity));
        let active = ledger
            .active_placement(PersistentPlacementId::new(key.region, uuid))
            .unwrap();
        assert_eq!(active.owner, OwnershipTarget::Region(key.region));
        assert_eq!(active.instance, Some(key.instance));
        assert_eq!(active.generation, key.generation);
        assert_eq!(active.entity, entity);
    }
}

#[test]
fn late_ledger_keeps_stacked_regions_independent() {
    let mut app = late_ledger_app();
    let keys =
        [-3, 5].map(|z| load_ready_region(&mut app, RegionId::new(asset_id(41), [2, -1, z])));
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    let reports = PartitionChunkLedger::reconcile_world(world);
    assert_eq!(reports.len(), 2);
    for (key, report) in keys.into_iter().zip(reports) {
        assert_eq!(report.activation, key);
        assert_eq!(report.refusal, None);
        assert_eq!(report.spawned_fresh, 2);
        assert_region_bindings(&app, key);
    }
    assert!(PartitionChunkLedger::reconcile_world(app.world_mut().unwrap()).is_empty());
    // The manual XY entry point can disambiguate a managed instance by its identity.
    app.world_mut().unwrap().resource_scope(
        |world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
            let key = keys[1];
            let repeat = ledger.reconcile_chunk(
                world,
                nara_scene::ChunkCoord2d::new(2, -1),
                key.region.scene,
                key.instance,
                &[],
            );
            assert_eq!(repeat.activation, key);
            assert!(repeat.already_reconciled);
        },
    );
    assert_eq!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .snapshot()
            .regions
            .len(),
        2
    );
}

#[test]
fn late_ledger_unload_clears_bindings_and_reload_advances_generation() {
    for z in [0, 7] {
        let mut app = late_ledger_app();
        let region = RegionId::new(asset_id(41), [2, -1, z]);
        let first = load_ready_region(&mut app, region);
        assert!(first.generation > 0);
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        assert_eq!(PartitionChunkLedger::reconcile_world(world).len(), 1);
        assert_region_bindings(&app, first);
        app.world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .despawn_scene(first.instance);
        until(&mut app, |app| {
            app.world()
                .resource::<SceneManager>()
                .state(first.instance)
                .is_none()
                .then_some(())
        });
        let ledger = app.world().resource::<PartitionChunkLedger>();
        assert_eq!(ledger.active_instance(region), None);
        assert_eq!(ledger.active_generation(region), None);
        assert_eq!(ledger.live_entity_count(region), 0);
        for slot in 1..=2 {
            assert_eq!(
                ledger.active_placement(PersistentPlacementId::new(region, entity_uuid(41, slot))),
                None
            );
        }
        let next = load_ready_region(&mut app, region);
        assert!(next.generation > first.generation);
        assert_region_bindings(&app, next);
        assert_eq!(
            app.world()
                .resource::<PartitionChunkLedger>()
                .chunk_visit_count(region),
            2
        );
    }
}

#[test]
fn b_p2_6_and_b_p2_8_duplicate_region_load_suppression_and_reconcile_world_preserves_manual_regions()
 {
    let scene_a = asset_id(41);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let mut app = base_app(build_source(vec![(
        scene_a,
        multi_entity_doc(scene_a, 41, 3, 0.0),
    )]));
    {
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_a).unwrap();
    }

    // Load region_a manually via SceneManager::load_region_scene (NOT via WorldPartitionState).
    let inst1 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst1) == Some(&SceneLoadState::Ready))
            .then_some(())
    });

    // B-P2-8: reconcile_world must NOT clobber manually loaded region_a!
    let reports = PartitionChunkLedger::reconcile_world(app.world_mut().unwrap());
    assert!(reports.is_empty());
    {
        let ledger = app.world().resource::<PartitionChunkLedger>();
        assert_eq!(ledger.active_instance(region_a), Some(inst1));
        assert_eq!(ledger.live_entity_count(region_a), 3);
        assert!(
            ledger
                .active_placement(PersistentPlacementId::new(region_a, entity_uuid(41, 1)))
                .is_some()
        );
    }

    // B-P2-6: loading a second instance of region_a while inst1 is live must suppress all 3
    // already-live entities so zero duplicates spawn!
    let inst2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    until(&mut app, |app| {
        (app.world().resource::<SceneManager>().state(inst2) == Some(&SceneLoadState::Ready))
            .then_some(())
    });
    for slot in 1..=3 {
        let uuid = entity_uuid(41, slot);
        assert_eq!(
            app.world()
                .iter_entities()
                .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(uuid)))
                .count(),
            1,
            "loading a second instance of an already-live region must never duplicate entity {slot}"
        );
    }

    // B-P2-8 part 2: if a region recorded in ledger via reconcile_chunk has an instance that is
    // no longer Ready, reconcile_world must clear BOTH live_entities AND active_placements!
    let scene_stale = asset_id(42);
    let region_stale = RegionId::new(scene_stale, [5, 5, 0]);
    let stale_uuid = entity_uuid(42, 1);
    let dummy_entity = app.world_mut().unwrap().spawn_empty().id();
    app.world_mut().unwrap().resource_scope(
        |world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
            let report = ledger.reconcile_chunk(
                world,
                nara_scene::ChunkCoord2d::new(5, 5),
                scene_stale,
                nara_scene::SceneInstanceId::from_raw(9999),
                &[(stale_uuid, dummy_entity)],
            );
            assert_eq!(report.refusal, None);
        },
    );
    assert!(
        app.world()
            .resource::<PartitionChunkLedger>()
            .active_placement(PersistentPlacementId::new(region_stale, stale_uuid))
            .is_some()
    );
    PartitionChunkLedger::reconcile_world(app.world_mut().unwrap());
    let ledger = app.world().resource::<PartitionChunkLedger>();
    assert_eq!(ledger.active_instance(region_stale), None);
    assert_eq!(ledger.live_entity_count(region_stale), 0);
    assert!(
        ledger
            .active_placement(PersistentPlacementId::new(region_stale, stale_uuid))
            .is_none(),
        "reconcile_world must prune active_placements consistently when clearing stale live_entities"
    );
}

#[test]
fn b_p2_7_prefab_targets_inbound_budget_pending_publish_refresh_and_live_grid_priority() {
    // --- (a) Transfer prefab_targets across migration (Prefab -> Scene -> PersistentWorld -> Scene) ---
    {
        let prefab_id = asset_id(43);
        let scene_b = asset_id(44);
        let scene_c = asset_id(45);
        let clip_id = asset_id(46);
        let root_uuid = entity_uuid(43, 1);
        let target_uuid = entity_uuid(43, 2);

        let mut prefab_doc = SceneDocument::new(prefab_id.to_string().parse().unwrap());
        let mut root_ent = SceneEntity::new(root_uuid, "AnimatedRoot");
        root_ent.set(&Transform::IDENTITY).unwrap();
        root_ent.set(&AnimationSource { clip: clip_id }).unwrap();
        let mut target_ent = SceneEntity::new(target_uuid, "TargetBone");
        target_ent.parent = Some(root_uuid);
        target_ent.set(&Transform::IDENTITY).unwrap();
        prefab_doc.entities.extend([root_ent, target_ent]);

        let schemas = catalog();
        let cooked_prefab = cook_prefab(prefab_id, &prefab_doc, &schemas, |_| {
            Err::<SceneDocument, _>("no nested prefab")
        })
        .unwrap();
        let prefab_asset = PrefabAsset::from_cooked(cooked_prefab.bytes).unwrap();

        let bytes_b = cook_flattened_scene(&multi_entity_doc(scene_b, 44, 1, 0.0), &schemas)
            .unwrap()
            .bytes;
        let bytes_c = cook_flattened_scene(&multi_entity_doc(scene_c, 45, 1, 10.0), &schemas)
            .unwrap()
            .bytes;
        let source = RuntimeAssetSource::from_npak_archive(Arc::new(
            NpakArchive::from_bytes(
                encode_npak(&[
                    NpakInput::new(
                        scene_b,
                        NpakEntryKind::Scene,
                        &bytes_b,
                        NpakCompression::None,
                    ),
                    NpakInput::new(
                        scene_c,
                        NpakEntryKind::Scene,
                        &bytes_c,
                        NpakCompression::None,
                    ),
                    NpakInput::new(
                        clip_id,
                        NpakEntryKind::PropertyAnimation,
                        &[1],
                        NpakCompression::None,
                    ),
                ])
                .unwrap(),
            )
            .unwrap(),
        ));
        let mut app = base_app(source);
        {
            let world = app.world_mut().unwrap();
            nara_asset::load_asset_sync::<SceneAsset>(world, scene_b).unwrap();
            nara_asset::load_asset_sync::<SceneAsset>(world, scene_c).unwrap();
        }
        let (inst_b, inst_c) = {
            let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
            (m.load_scene(scene_b), m.load_scene(scene_c))
        };
        until(&mut app, |app| {
            let m = app.world().resource::<SceneManager>();
            (m.state(inst_b) == Some(&SceneLoadState::Ready)
                && m.state(inst_c) == Some(&SceneLoadState::Ready))
            .then_some(())
        });

        let spawned = instantiate_prefab_asset_sync(
            app.world_mut().unwrap(),
            prefab_id,
            &prefab_asset,
            PrefabInstantiateOptions {
                skip_unregistered_dependencies: true,
                ..Default::default()
            },
        )
        .unwrap();
        let expected_target = app
            .world()
            .resource::<SceneManager>()
            .resolve_prefab_target(spawned.instance, spawned.root, target_uuid);
        assert_ne!(
            expected_target, target_uuid,
            "prefab instantiation remaps authored target UUID"
        );

        // Migrate prefab root -> scene_b -> PersistentWorld -> scene_c!
        SceneManager::migrate_entity_ownership(
            app.world_mut().unwrap(),
            spawned.root,
            MigrationTarget::Scene(inst_b),
        )
        .unwrap();
        assert_eq!(
            app.world()
                .resource::<SceneManager>()
                .resolve_prefab_target(inst_b, spawned.root, target_uuid),
            expected_target,
            "prefab_targets must transfer to destination scene instance"
        );
        SceneManager::migrate_entity_ownership(
            app.world_mut().unwrap(),
            spawned.root,
            MigrationTarget::PersistentWorld,
        )
        .unwrap();
        SceneManager::migrate_entity_ownership(
            app.world_mut().unwrap(),
            spawned.root,
            MigrationTarget::Scene(inst_c),
        )
        .unwrap();
        assert_eq!(
            app.world()
                .resource::<SceneManager>()
                .resolve_prefab_target(inst_c, spawned.root, target_uuid),
            expected_target,
            "prefab_targets must survive PersistentWorld round-trip"
        );
    }

    // --- (b) Inbound template decode honors SceneWorkBudget & (c) PendingPublish refreshes state ---
    {
        let scene_a = asset_id(47);
        let scene_b = asset_id(48);
        let region_a = RegionId::new(scene_a, [0, 0, 0]);
        let region_b = RegionId::new(scene_b, [1, 0, 0]);

        let mut doc_a = SceneDocument::new(scene_a.to_string().parse().unwrap());
        for slot in 1..=3 {
            let mut ent = SceneEntity::new(entity_uuid(47, slot), format!("Door_{slot}"));
            ent.set(&Transform::from_xyz(f32::from(slot), 0.0, 0.0))
                .unwrap();
            ent.set(&DoorState { open: false }).unwrap();
            doc_a.entities.push(ent);
        }
        let mut doc_b = SceneDocument::new(scene_b.to_string().parse().unwrap());
        let mut anchor = SceneEntity::new(entity_uuid(48, 1), "Anchor");
        anchor.set(&Transform::IDENTITY).unwrap();
        doc_b.entities.push(anchor);

        let mut app = base_app(build_source(vec![(scene_a, doc_a), (scene_b, doc_b)]));
        {
            let world = app.world_mut().unwrap();
            world.init_resource::<PartitionChunkLedger>();
            world
                .resource_mut::<PartitionEntityStateAppliers>()
                .register_component::<DoorState>("door_open", |door, ctx| {
                    if ctx.state.get("open").map(String::as_str) == Some("true") {
                        door.open = true;
                    }
                    Ok(())
                });
            nara_asset::load_asset_sync::<SceneAsset>(world, scene_a).unwrap();
            nara_asset::load_asset_sync::<SceneAsset>(world, scene_b).unwrap();
        }
        let (inst_a, inst_b) = {
            let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
            (m.load_region_scene(region_a), m.load_region_scene(region_b))
        };
        until(&mut app, |app| {
            let m = app.world().resource::<SceneManager>();
            (m.state(inst_a) == Some(&SceneLoadState::Ready)
                && m.state(inst_b) == Some(&SceneLoadState::Ready))
            .then_some(())
        });

        // Migrate all 3 doors A -> B, then unload B.
        for slot in 1..=3 {
            let e = app
                .world()
                .resource::<SceneManager>()
                .entities(inst_a)
                .unwrap()[&entity_uuid(47, slot)];
            SceneManager::migrate_entity_ownership(
                app.world_mut().unwrap(),
                e,
                MigrationTarget::Scene(inst_b),
            )
            .unwrap();
        }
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

        // Reload B under tight budget (1 col, 1 row/step) AND publish gate!
        {
            let world = app.world_mut().unwrap();
            world.insert_resource(SceneWorkBudget::deterministic(1, 1, 64));
            world
                .resource_mut::<SceneActivationGate>()
                .register_publish_participant("test.inbound.gate");
        }
        let inst_b2 = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .load_region_scene(region_b);
        let gen_b2 = app
            .world()
            .resource::<SceneManager>()
            .generation(inst_b2)
            .unwrap();

        let mut inbound_preparing_ticks = 0usize;
        until(&mut app, |app| {
            match app.world().resource::<SceneManager>().state(inst_b2) {
                Some(SceneLoadState::Preparing { total_rows: 3, .. }) => {
                    inbound_preparing_ticks += 1;
                    None
                }
                Some(SceneLoadState::PendingPublish) => Some(()),
                _ => None,
            }
        });
        assert!(
            inbound_preparing_ticks >= 2,
            "advance_inbound_templates must pace multi-record decode across ticks under SceneWorkBudget, observed {inbound_preparing_ticks} ticks"
        );

        // (c) While B2 is paused in PendingPublish, mutate door #1 in ledger to open="true"!
        let door1_placement = PersistentPlacementId::new(region_a, entity_uuid(47, 1));
        app.world_mut()
            .unwrap()
            .resource_mut::<PartitionChunkLedger>()
            .record_placement_mutated(door1_placement, "open", "true");
        app.world_mut()
            .unwrap()
            .resource_mut::<SceneActivationGate>()
            .ack_publish(
                SceneActivationKey::new(region_b, inst_b2, gen_b2),
                "test.inbound.gate",
            );
        until(&mut app, |app| {
            (app.world().resource::<SceneManager>().state(inst_b2) == Some(&SceneLoadState::Ready))
                .then_some(())
        });
        let door1_live = app
            .world()
            .resource::<PartitionChunkLedger>()
            .live_placement_entity(door1_placement)
            .unwrap();
        assert!(
            app.world().get::<DoorState>(door1_live).unwrap().open,
            "commit_instance must refresh inbound persisted_state right before publish"
        );
    }

    // --- (d) auto_migrate_tracked_entities reads live WorldPartitionGridSource (no 1-frame lag)
    //         and respects cell.priority on overlapping cells ---
    {
        let scene_a = asset_id(49);
        let scene_low = asset_id(50);
        let scene_high = asset_id(51);

        let mut app = base_app(build_source(vec![
            (scene_a, multi_entity_doc(scene_a, 49, 1, 4.0)),
            (scene_low, multi_entity_doc(scene_low, 50, 1, 20.0)),
            (scene_high, multi_entity_doc(scene_high, 51, 1, 20.0)),
        ]));
        {
            let world = app.world_mut().unwrap();
            world.init_resource::<PartitionChunkLedger>();
            for s in [scene_a, scene_low, scene_high] {
                nara_asset::load_asset_sync::<SceneAsset>(world, s).unwrap();
            }
            // Start with an empty resource grid, and author the real grid via WorldPartitionGridSource!
            let overlap =
                WorldPartitionBounds3d::new([16.0, -10.0, -10.0], [32.0, 10.0, 10.0]).unwrap();
            world.spawn(WorldPartitionGridSource {
                cell_size: 16.0,
                load_radius: 100.0,
                unload_radius: 120.0,
                max_concurrent_preloads: 4,
                max_activations_per_frame: 4,
                cells: vec![
                    WorldPartitionCellSource {
                        hlod_scene: None,
                        coord: IVec3::new(0, 0, 0),
                        scene: scene_a,
                        bounds: None,
                        priority: 0,
                    },
                    // Lower-priority cell intentionally placed FIRST in `cells`!
                    WorldPartitionCellSource {
                        hlod_scene: None,
                        coord: IVec3::new(1, 0, 0),
                        scene: scene_low,
                        bounds: Some(overlap),
                        priority: 1,
                    },
                    // Higher-priority overlapping cell placed SECOND!
                    WorldPartitionCellSource {
                        hlod_scene: None,
                        coord: IVec3::new(1, 0, 0),
                        scene: scene_high,
                        bounds: Some(overlap),
                        priority: 10,
                    },
                ],
            });
            world.spawn((
                StreamingSource3d::default(),
                Transform::from_xyz(12.0, 0.0, 0.0),
            ));
        }

        // Wait for all 3 regions streamed via WorldPartitionGridSource to be Ready.
        let (inst_a, inst_high) = until(&mut app, |app| {
            let state = app.world().resource::<WorldPartitionState>();
            let m = app.world().resource::<SceneManager>();
            let a = state.instance(scene_a)?;
            let lo = state.instance(scene_low)?;
            let hi = state.instance(scene_high)?;
            (m.state(a) == Some(&SceneLoadState::Ready)
                && m.state(lo) == Some(&SceneLoadState::Ready)
                && m.state(hi) == Some(&SceneLoadState::Ready))
            .then_some((a, hi))
        });

        // Attach PartitionTrackedEntity and move into the overlapping [16..32] zone:
        // must migrate immediately into higher-priority `scene_high` (NOT `scene_low`)!
        let tracked = app
            .world()
            .resource::<SceneManager>()
            .entities(inst_a)
            .unwrap()[&entity_uuid(49, 1)];
        {
            let world = app.world_mut().unwrap();
            world.entity_mut(tracked).insert(PartitionTrackedEntity {
                fallback_to_persistent_world: false,
            });
            world.get_mut::<Transform>(tracked).unwrap().translation.x = 24.0;
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().get::<SceneMember>(tracked),
            Some(&SceneMember(inst_high)),
            "auto_migrate_tracked_entities must pick higher cell.priority on overlapping cells"
        );

        // Now verify zero 1-frame lag when replacing WorldPartitionGridSource on the SAME frame:
        // despawn old grid source, spawn new grid source where cell [1,0,0] has scene_low priority 50
        // and scene_high priority 1 -> auto_migrate_tracked_entities must switch on the VERY NEXT tick!
        let old_sources: Vec<_> = {
            let world = app.world_mut().unwrap();
            let mut q = world.query::<(nara_ecs::Entity, &WorldPartitionGridSource)>();
            q.iter(world).map(|(e, _)| e).collect()
        };
        let inst_low = app
            .world()
            .resource::<WorldPartitionState>()
            .instance(scene_low)
            .unwrap();
        {
            let world = app.world_mut().unwrap();
            for e in old_sources {
                world.despawn(e);
            }
            let overlap =
                WorldPartitionBounds3d::new([16.0, -10.0, -10.0], [32.0, 10.0, 10.0]).unwrap();
            world.spawn(WorldPartitionGridSource {
                cell_size: 16.0,
                load_radius: 100.0,
                unload_radius: 120.0,
                max_concurrent_preloads: 4,
                max_activations_per_frame: 4,
                cells: vec![
                    WorldPartitionCellSource {
                        hlod_scene: None,
                        coord: IVec3::new(0, 0, 0),
                        scene: scene_a,
                        bounds: None,
                        priority: 0,
                    },
                    WorldPartitionCellSource {
                        hlod_scene: None,
                        coord: IVec3::new(1, 0, 0),
                        scene: scene_low,
                        bounds: Some(overlap),
                        priority: 50,
                    },
                    WorldPartitionCellSource {
                        hlod_scene: None,
                        coord: IVec3::new(1, 0, 0),
                        scene: scene_high,
                        bounds: Some(overlap),
                        priority: 1,
                    },
                ],
            });
        }
        // Single update tick: auto_migrate_tracked_entities runs BEFORE stream_chunks and MUST read
        // the newly spawned WorldPartitionGridSource live with zero 1-frame lag!
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().get::<SceneMember>(tracked),
            Some(&SceneMember(inst_low)),
            "auto_migrate_tracked_entities must read live WorldPartitionGridSource with zero 1-frame lag"
        );
    }
}

#[test]
fn t07_region_reuses_pending_and_ready_then_releases_every_binding() {
    let scene = asset_id(61);
    let region = RegionId::new(scene, [4, 5, 6]);
    let mut app = base_app(build_source(vec![(
        scene,
        multi_entity_doc(scene, 61, 3, 0.0),
    )]));
    app.world_mut()
        .unwrap()
        .init_resource::<PartitionChunkLedger>();
    let product = AssetProductRef::primary(scene);
    let mut previous = None;
    for generation in 1..=2 {
        let mut manager = app.world_mut().unwrap().resource_mut::<SceneManager>();
        let id = manager.load_region_scene(region);
        assert_ne!(Some(id), previous);
        assert_eq!(manager.load_region_scene(region), id);
        until(&mut app, |app| {
            app.world()
                .resource::<SceneManager>()
                .state(id)?
                .is_ready()
                .then_some(())
        });
        let world = app.world_mut().unwrap();
        let leases = world
            .resource::<AssetServer>()
            .leases()
            .lease_count(product);
        assert!(leases > 0);
        assert_eq!(
            world
                .resource_mut::<SceneManager>()
                .load_region_scene(region),
            id
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(
            world
                .resource::<AssetServer>()
                .leases()
                .lease_count(product),
            leases
        );
        let ledger = world.resource::<PartitionChunkLedger>();
        assert_eq!(ledger.chunk_visit_count(region), generation);
        assert_eq!(ledger.active_generation(region), Some(generation));
        assert_eq!(ledger.active_instance(region), Some(id));
        assert_eq!(ledger.live_entity_count(region), 3);
        let placements =
            [1, 2, 3].map(|slot| PersistentPlacementId::new(region, entity_uuid(61, slot)));
        let live = placements.map(|p| {
            let active = ledger.active_placement(p).unwrap();
            assert_eq!((active.instance, active.generation), (Some(id), generation));
            assert_eq!(ledger.live_entity(region, p.entity), Some(active.entity));
            assert_eq!(
                world.get::<SceneMember>(active.entity),
                Some(&SceneMember(id))
            );
            active.entity
        });
        world.resource_mut::<SceneManager>().despawn_scene(id);
        until(&mut app, |app| {
            app.world()
                .resource::<SceneManager>()
                .state(id)
                .is_none()
                .then_some(())
        });
        let world = app.world();
        let ledger = world.resource::<PartitionChunkLedger>();
        assert_eq!(ledger.active_instance(region), None);
        assert_eq!(ledger.live_entity_count(region), 0);
        assert!(
            placements
                .iter()
                .all(|p| ledger.active_placement(*p).is_none())
        );
        assert!(live.iter().all(|e| world.get_entity(*e).is_err()));
        assert_eq!(
            world
                .resource::<AssetServer>()
                .leases()
                .lease_count(product),
            0
        );
        previous = Some(id);
    }
}

#[test]
fn first_migration_updates_persisted_coordinates_for_the_entire_subtree() {
    let a = RegionId::new(asset_id(62), [0; 3]);
    let b = RegionId::new(asset_id(63), [-4, 7, 2]);
    let mut doc = multi_entity_doc(a.scene, 62, 2, 0.0);
    let root = entity_uuid(62, 1);
    let child = entity_uuid(62, 2);
    doc.entities[1].parent = Some(root);
    let mut app = base_app(build_source(vec![
        (a.scene, doc),
        (b.scene, multi_entity_doc(b.scene, 63, 1, 0.0)),
    ]));
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    let mut manager = world.resource_mut::<SceneManager>();
    let (ia, ib) = (manager.load_region_scene(a), manager.load_region_scene(b));
    until(&mut app, |app| {
        [ia, ib]
            .iter()
            .all(|i| {
                app.world().resource::<SceneManager>().state(*i) == Some(&SceneLoadState::Ready)
            })
            .then_some(())
    });
    let world = app.world_mut().unwrap();
    let entity = world.resource::<SceneManager>().entities(ia).unwrap()[&root];
    let child_entity = world.resource::<SceneManager>().entities(ia).unwrap()[&child];
    world.resource_scope(|world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
        for (id, live) in [(root, entity), (child, child_entity)] {
            ledger.record_region_mutated_in_world(world, a, id, "hp", "77");
            // Exercise placement inference from the home scene and entity identity.
            world.entity_mut(live).remove::<PersistentPlacement>();
            assert_eq!(
                world.get::<ChunkEntityPersistedState>(live).unwrap().region,
                a
            );
        }
    });
    SceneManager::migrate_entity_ownership(world, entity, MigrationTarget::Scene(ib)).unwrap();
    for live in [entity, child_entity] {
        let persisted = world.get::<ChunkEntityPersistedState>(live).unwrap();
        assert_eq!(persisted.region, b);
        assert_eq!(persisted.chunk, nara_scene::ChunkCoord2d::new(-4, 7));
        assert_eq!(persisted.state["hp"], "77");
    }
}

#[test]
fn t06_flush_revalidates_ledger_inbound_hierarchy_and_components_before_gate_commit() {
    let a = RegionId::new(asset_id(62), [0; 3]);
    let b = RegionId::new(asset_id(63), [1, 0, 0]);
    let mut doc = multi_entity_doc(a.scene, 62, 2, 0.0);
    let root = entity_uuid(62, 1);
    let child = entity_uuid(62, 2);
    doc.entities[1].parent = Some(root);
    let mut app = base_app(build_source(vec![
        (a.scene, doc),
        (b.scene, multi_entity_doc(b.scene, 63, 1, 0.0)),
    ]));
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    let mut manager = world.resource_mut::<SceneManager>();
    let (ia, ib) = (manager.load_region_scene(a), manager.load_region_scene(b));
    until(&mut app, |app| {
        [ia, ib]
            .iter()
            .all(|i| {
                app.world().resource::<SceneManager>().state(*i) == Some(&SceneLoadState::Ready)
            })
            .then_some(())
    });
    let world = app.world_mut().unwrap();
    let entity = world.resource::<SceneManager>().entities(ia).unwrap()[&root];
    SceneManager::migrate_entity_ownership(world, entity, MigrationTarget::Scene(ib)).unwrap();
    for id in [ia, ib] {
        world.resource_mut::<SceneManager>().despawn_scene(id);
    }
    until(&mut app, |app| {
        [ia, ib]
            .iter()
            .all(|i| app.world().resource::<SceneManager>().state(*i).is_none())
            .then_some(())
    });
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneActivationGate>()
        .register_lifecycle_reader("reader");
    for case in 0..6 {
        let world = app.world_mut().unwrap();
        world.resource_mut::<ScenePrePublishHooks>().register(
            "defer",
            move |world, _, entities| {
                let entity = entities[&child];
                world
                    .commands()
                    .queue(move |world: &mut nara_ecs::World| match case {
                        0 => {
                            world
                                .resource_mut::<PartitionChunkLedger>()
                                .record_region_mutated(b, entity_uuid(63, 1), "v", "1");
                        }
                        1 => {
                            world.despawn(entity);
                        }
                        2 => {
                            world.entity_mut(entity).remove::<ChildOf>();
                        }
                        3 => {
                            world.entity_mut(entity).remove::<EntityIdentity>();
                        }
                        4 => {
                            world.entity_mut(entity).insert(EntityIdentity(root));
                        }
                        _ => {
                            world.entity_mut(entity).remove::<NpcTag>();
                        }
                    });
                Ok(())
            },
        );
        let id = world.resource_mut::<SceneManager>().load_region_scene(b);
        until(&mut app, |app| {
            app.world()
                .resource::<SceneManager>()
                .state(id)?
                .is_pending_publish()
                .then_some(())
        });
        let world = app.world_mut().unwrap();
        let key = SceneActivationKey::new(
            b,
            id,
            world.resource::<SceneManager>().generation(id).unwrap(),
        );
        assert!(
            world
                .resource_mut::<SceneActivationGate>()
                .ack_publish(key, "reader")
        );
        until(&mut app, |app| {
            app.world()
                .resource::<SceneManager>()
                .state(id)?
                .is_failed()
                .then_some(())
        });
        let world = app.world_mut().unwrap();
        assert!(
            world
                .resource_mut::<SceneActivationGate>()
                .take_cancelled_publishes("reader")
                .contains(&key)
        );
        assert!(
            world
                .iter_entities()
                .all(|e| e.get::<PersistentPlacement>().is_none())
        );
        let ledger = world.resource::<PartitionChunkLedger>();
        assert_eq!(ledger.active_instance(b), None);
        assert_eq!(ledger.chunk_visit_count(b), 1);
        assert_eq!(ledger.live_entity_count(b), 0);
        for uuid in [root, child] {
            assert!(
                ledger
                    .active_placement(PersistentPlacementId::new(a, uuid))
                    .is_none()
            );
        }
    }
}

#[test]
fn pending_publish_recovers_a_lifted_suppression_and_replans_inbound_rows() {
    let a = RegionId::new(asset_id(64), [0; 3]);
    let b = RegionId::new(asset_id(65), [1, 0, 0]);
    let local = entity_uuid(65, 1);
    let incoming = entity_uuid(64, 1);
    let mut app = base_app(build_source(vec![
        (a.scene, multi_entity_doc(a.scene, 64, 2, 0.0)),
        (b.scene, multi_entity_doc(b.scene, 65, 1, 0.0)),
    ]));
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    world
        .resource_mut::<PartitionChunkLedger>()
        .record_region_despawned(b, local);
    world
        .resource_mut::<SceneActivationGate>()
        .register_publish_participant("hold");
    world.insert_resource(SceneWorkBudget::deterministic(1, 1, 64));
    let id = world.resource_mut::<SceneManager>().load_region_scene(b);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(id)?
            .is_pending_publish()
            .then_some(())
    });
    let world = app.world_mut().unwrap();
    let mut ledger = world.resource_mut::<PartitionChunkLedger>();
    ledger
        .try_record_region_mutated(b, local, "recovered", "yes")
        .unwrap();
    let mut snapshot = ledger.snapshot();
    let placement = PersistentPlacementId::new(a, incoming);
    snapshot.regions[0].inbound.push(MigratedInboundRecord {
        placement,
        template_scene: a.scene,
        template_entity: incoming,
        absolute_translation: [0.; 3].into(),
        rotation: Quat::IDENTITY,
        scale: Vec3::ONE,
        persisted_state: None,
    });
    snapshot.regions.push(ChunkStateSnapshot {
        region: a,
        visit_count: 0,
        entities: vec![ChunkEntityStateSnapshot {
            entity: incoming,
            state: ChunkEntityState::Migrated {
                destination: OwnershipTarget::Region(b),
            },
        }],
        inbound: vec![],
    });
    world.insert_resource(PartitionChunkLedger::try_from_snapshot(snapshot).unwrap());
    assert!(
        world
            .resource_mut::<SceneActivationGate>()
            .ack_publish(SceneActivationKey::new(b, id, 1), "hold")
    );
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(id)?
            .is_ready()
            .then_some(())
    });
    let ledger = app.world().resource::<PartitionChunkLedger>();
    assert_eq!(ledger.live_entity_count(b), 2);
    assert!(ledger.live_placement_entity(placement).is_some());
    assert!(ledger.live_entity(b, local).is_some());
}

#[test]
fn splitting_a_persistent_child_preserves_siblings_and_rejects_non_region_targets() {
    let a = RegionId::new(asset_id(66), [0; 3]);
    let b = RegionId::new(asset_id(67), [1, 0, 0]);
    let mut doc = multi_entity_doc(a.scene, 66, 3, 0.0);
    for child in doc.entities.iter_mut().skip(1) {
        child.parent = Some(entity_uuid(66, 1));
    }
    let mut app = base_app(build_source(vec![
        (a.scene, doc),
        (b.scene, multi_entity_doc(b.scene, 67, 1, 0.0)),
    ]));
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    let mut m = world.resource_mut::<SceneManager>();
    let (ia, ib, plain) = (
        m.load_region_scene(a),
        m.load_region_scene(b),
        m.load_scene(b.scene),
    );
    until(&mut app, |app| {
        [ia, ib, plain]
            .iter()
            .all(|i| {
                app.world().resource::<SceneManager>().state(*i) == Some(&SceneLoadState::Ready)
            })
            .then_some(())
    });
    let world = app.world_mut().unwrap();
    let [root, child, sibling] = [1, 2, 3]
        .map(|slot| world.resource::<SceneManager>().entities(ia).unwrap()[&entity_uuid(66, slot)]);
    let before = world.resource::<PartitionChunkLedger>().snapshot();
    assert!(
        SceneManager::migrate_entity_ownership(world, child, MigrationTarget::Scene(plain))
            .is_err()
    );
    assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), root);
    assert_eq!(world.resource::<PartitionChunkLedger>().snapshot(), before);
    SceneManager::migrate_entity_ownership(world, root, MigrationTarget::PersistentWorld).unwrap();
    SceneManager::migrate_entity_ownership(world, child, MigrationTarget::Scene(ib)).unwrap();
    for i in [ia, ib] {
        world.resource_mut::<SceneManager>().despawn_scene(i);
    }
    until(&mut app, |app| {
        app.world().get_entity(child).is_err().then_some(())
    });
    for e in [root, sibling] {
        assert!(
            app.world()
                .resource::<SceneManager>()
                .is_persistent_world_entity(e)
        );
    }
    assert_eq!(app.world().get::<ChildOf>(sibling).unwrap().parent(), root);
    assert!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(a.scene))
    );
    app.world()
        .resource::<PartitionChunkLedger>()
        .snapshot()
        .validate()
        .unwrap();
}

#[test]
fn abort_and_immediate_reprepare_preserve_each_attempt_receipt() {
    let mut gate = SceneActivationGate::default();
    let key = SceneActivationKey::new(
        RegionId::new(asset_id(80), [0; 3]),
        nara_scene::SceneInstanceId::from_raw(1),
        1,
    );
    gate.register_lifecycle_reader("late");
    let mut cancelled = std::collections::BTreeSet::new();
    for _ in 0..2 {
        assert!(gate.prepare_publish(key));
        assert!(cancelled.insert((key, gate.publish_attempt(key).unwrap())));
        assert!(gate.ack_publish(key, "late"));
        gate.abort(key);
    }
    assert!(gate.prepare_publish(key));
    assert!(!gate.is_publish_acked(key));
    assert_eq!(gate.take_cancelled_publish_attempts("late"), cancelled);
    let current = gate.publish_attempt(key).unwrap();
    assert!(gate.ack_publish(key, "late") && gate.commit_publish(key));
    assert!(gate.prepare_retire(key));
    assert!(gate.retire_attempt(key).unwrap() > current);
}

fn load_ready(app: &mut App, region: RegionId) -> nara_scene::SceneInstanceId {
    let id = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region);
    until(app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(id)?
            .is_ready()
            .then_some(id)
    })
}

fn streaming_grid(scene: AssetId) -> WorldPartitionGrid {
    WorldPartitionGrid {
        cell_size: 1.,
        load_radius: 10.,
        unload_radius: 12.,
        cells: vec![WorldPartitionCell {
            hlod_scene: None,
            coord: [5, 0, 0],
            scene,
            bounds: None,
            priority: 0,
        }],
        ..Default::default()
    }
}

#[test]
fn immediate_region_reload_waits_for_retirement_gate_budget_and_partition_reset() {
    for (gated, reset) in [(true, false), (false, false), (true, true)] {
        let scene = asset_id(81);
        let region = RegionId::new(scene, [5, 0, 0]);
        let mut app = base_app(build_source(vec![(
            scene,
            multi_entity_doc(scene, 81, 12, 0.),
        )]));
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene).unwrap();
        let old = if reset {
            world.insert_resource(streaming_grid(scene));
            world.spawn((StreamingSource3d::default(), Transform::IDENTITY));
            until(&mut app, |app| {
                let id = app
                    .world()
                    .resource::<WorldPartitionState>()
                    .instance(scene)?;
                app.world()
                    .resource::<SceneManager>()
                    .state(id)?
                    .is_ready()
                    .then_some(id)
            })
        } else {
            load_ready(&mut app, region)
        };
        let world = app.world_mut().unwrap();
        let old_entities = world
            .resource::<SceneManager>()
            .entities(old)
            .unwrap()
            .clone();
        let key = SceneActivationKey::new(
            region,
            old,
            world.resource::<SceneManager>().generation(old).unwrap(),
        );
        world.insert_resource(SceneWorkBudget::deterministic(128, 8192, 1));
        if gated {
            world
                .resource_mut::<SceneActivationGate>()
                .register_retire_participant("physics");
        }
        if reset {
            world.resource_scope(|world, mut state: nara_ecs::Mut<WorldPartitionState>| {
                state.reset(&mut world.resource_mut::<SceneManager>())
            });
        } else {
            world.resource_mut::<SceneManager>().despawn_scene(old);
        }
        let new = world
            .resource_mut::<SceneManager>()
            .load_region_scene(region);
        assert_ne!(old, new);
        until(&mut app, |app| {
            let world = app.world();
            let state = world.resource::<SceneManager>().state(new)?;
            assert!(!state.is_ready());
            state.is_pending_publish().then_some(())
        });
        assert!(
            old_entities
                .values()
                .any(|&e| app.world().get_entity(e).is_ok())
        );
        if gated {
            assert!(
                app.world_mut()
                    .unwrap()
                    .resource_mut::<SceneActivationGate>()
                    .ack_retire(key, "physics")
            );
        }
        until(&mut app, |app| {
            let world = app.world();
            let ready = world.resource::<SceneManager>().state(new)?.is_ready();
            if old_entities.values().any(|&e| world.get_entity(e).is_ok()) {
                assert!(!ready);
                assert_eq!(
                    world
                        .resource::<PartitionChunkLedger>()
                        .active_instance(region),
                    None
                );
                assert!(
                    world
                        .iter_entities()
                        .all(|e| e.get::<SceneMember>() != Some(&SceneMember(new)))
                );
            }
            ready.then_some(())
        });
        assert_eq!(
            app.world()
                .resource::<PartitionChunkLedger>()
                .live_entity_count(region),
            12
        );
    }
}

#[test]
fn dynamic_shared_cells_keep_the_live_owner_and_ledger_through_reload() {
    let scene = asset_id(82);
    let region = RegionId::new(scene, [5, 0, 0]);
    let mut app = base_app(build_source(vec![(
        scene,
        multi_entity_doc(scene, 82, 2, 0.),
    )]));
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    world
        .resource_mut::<PartitionChunkLedger>()
        .record_region_despawned(region, entity_uuid(82, 1));
    world
        .resource_mut::<PartitionChunkLedger>()
        .record_region_mutated(region, entity_uuid(82, 2), "name", "saved");
    let mut grid = streaming_grid(scene);
    let original = grid.cells[0];
    let lower = WorldPartitionCell {
        hlod_scene: None,
        coord: [-2, 0, 0],
        ..original
    };
    world.spawn((StreamingSource3d::default(), Transform::IDENTITY));
    let mut previous = None;
    for cells in [
        vec![original],
        vec![original, lower],
        vec![lower],
        vec![original],
        vec![],
        vec![lower],
    ] {
        grid.cells = cells;
        app.world_mut().unwrap().insert_resource(grid.clone());
        if grid.cells.is_empty() {
            until(&mut app, |app| {
                app.world()
                    .resource::<PartitionChunkLedger>()
                    .active_instance(region)
                    .is_none()
                    .then_some(())
            });
            previous = None;
            continue;
        }
        let id = until(&mut app, |app| {
            let world = app.world();
            let id = world.resource::<WorldPartitionState>().instance(scene)?;
            world
                .resource::<SceneManager>()
                .state(id)?
                .is_ready()
                .then_some(id)
        });
        if let Some(old) = previous {
            assert_eq!(old, id);
        }
        previous = Some(id);
        let world = app.world();
        let ledger = world.resource::<PartitionChunkLedger>();
        assert_eq!(ledger.active_instance(region), Some(id));
        assert_eq!(ledger.live_entity_count(region), 1);
        let live = ledger.live_entity(region, entity_uuid(82, 2)).unwrap();
        assert_eq!(
            world.get::<ChunkEntityPersistedState>(live).unwrap().state["name"],
            "saved"
        );
    }
}

#[test]
fn tail_decode_failures_consume_the_shared_tick_budget() {
    let scene = asset_id(83);
    let mut doc = SceneDocument::new(scene.to_string().parse().unwrap());
    for slot in 1..=8 {
        let mut row = SceneEntity::new(entity_uuid(83, slot), "");
        row.set(&DoorState { open: true }).unwrap();
        doc.entities.push(row);
    }
    let mut bytes = cook_flattened_scene(&doc, &catalog()).unwrap().bytes;
    // A valid column layout with a malformed final Postcard bool passes asset parsing.
    let header = [7, 0, 0, 0, 1, 0, 0, 0, 1];
    let offset = bytes
        .windows(header.len())
        .rposition(|w| w == header)
        .unwrap();
    bytes[offset + 8] = 2;
    let input = NpakInput::new(scene, NpakEntryKind::Scene, &bytes, NpakCompression::None);
    let source = RuntimeAssetSource::from_npak_archive(Arc::new(
        NpakArchive::from_bytes(encode_npak(&[input]).unwrap()).unwrap(),
    ));
    let mut app = base_app(source);
    let world = app.world_mut().unwrap();
    nara_asset::load_asset_sync::<SceneAsset>(world, scene).unwrap();
    // Three selection passes plus eight payloads leave no rows for the next request.
    world.insert_resource(SceneWorkBudget::deterministic(100, 32, 8));
    let ids = [0, 1, 2].map(|_| world.resource_mut::<SceneManager>().load_scene(scene));
    for failed in 1..=ids.len() {
        app.update_with_delta(Duration::ZERO).unwrap();
        let manager = app.world().resource::<SceneManager>();
        assert_eq!(
            ids.iter()
                .filter(|&&id| manager.state(id).unwrap().is_failed())
                .count(),
            failed
        );
        for &id in &ids[failed..] {
            assert!(matches!(
                manager.state(id),
                Some(SceneLoadState::Preparing {
                    decoded_rows: 0,
                    ..
                })
            ));
        }
    }
}

fn hierarchy_source(parent_first: bool) -> RuntimeAssetSource {
    let a = asset_id(84);
    let b = asset_id(85);
    let mut doc = multi_entity_doc(a, 84, 2, 0.);
    let root = if parent_first { 1 } else { 2 };
    doc.entities[2 - root].parent = Some(entity_uuid(84, root as u8));
    build_source(vec![(a, doc), (b, multi_entity_doc(b, 85, 1, 0.))])
}

fn assert_bound_graph(
    world: &mut nara_ecs::World,
    entity: nara_ecs::Entity,
    ctx: &nara_scene::PartitionApplyContext<'_>,
) -> Result<(), String> {
    let other = if let Some(parent) = world.get::<ChildOf>(entity) {
        parent.parent()
    } else {
        world.get::<nara_ecs::Children>(entity).unwrap()[0]
    };
    let peer = world
        .get::<PersistentPlacement>(other)
        .expect("peer placement must precede all callbacks")
        .0;
    assert_eq!(peer.home_region, ctx.placement.home_region);
    assert_ne!(peer.entity, ctx.placement.entity);
    assert_eq!(
        world.get::<EntityIdentity>(other),
        Some(&EntityIdentity(peer.entity))
    );
    assert_eq!(
        world
            .get::<ChunkEntityPersistedState>(other)
            .unwrap()
            .entity,
        peer.entity
    );
    world
        .resource_mut::<SpawnObserverLog>()
        .identities
        .push(ctx.placement.entity);
    Ok(())
}

fn saved_hierarchy(parent_first: bool) -> PartitionLedgerSnapshot {
    let home = RegionId::new(asset_id(84), [0; 3]);
    let mut app = base_app(hierarchy_source(parent_first));
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    world.init_resource::<SpawnObserverLog>();
    for slot in 1..=2 {
        world
            .resource_mut::<PartitionChunkLedger>()
            .record_region_mutated(home, entity_uuid(84, slot), "name", "saved");
    }
    world
        .resource_mut::<PartitionEntityStateAppliers>()
        .register("graph", assert_bound_graph);
    let id = load_ready(&mut app, home);
    let world = app.world_mut().unwrap();
    assert_eq!(world.resource::<SpawnObserverLog>().identities.len(), 2);
    let uuid = entity_uuid(84, if parent_first { 1 } else { 2 });
    let root = world.resource::<SceneManager>().entities(id).unwrap()[&uuid];
    SceneManager::migrate_entity_ownership(world, root, MigrationTarget::PersistentWorld).unwrap();
    world.resource::<PartitionChunkLedger>().snapshot()
}

#[test]
fn region_and_persistent_restore_bind_both_uuid_orders_before_any_applier() {
    for parent_first in [true, false] {
        let snapshot = saved_hierarchy(parent_first);
        let mut app = base_app(hierarchy_source(parent_first));
        let world = app.world_mut().unwrap();
        world.insert_resource(PartitionChunkLedger::try_from_snapshot(snapshot).unwrap());
        world.init_resource::<SpawnObserverLog>();
        world
            .resource_mut::<PartitionEntityStateAppliers>()
            .register("graph", assert_bound_graph);
        assert_eq!(
            SceneManager::spawn_persistent_world_from_ledger(world)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(world.resource::<SpawnObserverLog>().identities.len(), 2);
    }
}

#[test]
fn persistent_staging_cannot_migrate_to_a_ready_region_or_leak_on_rollback() {
    let snapshot = saved_hierarchy(true);
    let b = RegionId::new(asset_id(85), [1, 0, 0]);
    let mut app = base_app(hierarchy_source(true));
    app.world_mut()
        .unwrap()
        .insert_resource(PartitionChunkLedger::try_from_snapshot(snapshot).unwrap());
    let dest = load_ready(&mut app, b);
    let world = app.world_mut().unwrap();
    let before = world.resource::<PartitionChunkLedger>().snapshot();
    let members = world
        .resource::<SceneManager>()
        .entities(dest)
        .unwrap()
        .clone();
    let product = AssetProductRef::primary(asset_id(84));
    let leases = world
        .resource::<AssetServer>()
        .leases()
        .lease_count(product);
    world.resource_mut::<PartitionEntityStateAppliers>().register("stage",move |world,entity,_|{
        assert!(matches!(SceneManager::migrate_entity_ownership(world,entity,MigrationTarget::Scene(dest)),Err(SceneError::MigrationSourceMissing{entity:e}) if e==entity));
        Err("roll back staging".into())
    });
    assert!(
        matches!(SceneManager::spawn_persistent_world_from_ledger(world),Err(SceneError::ValidationFailed{message,..}) if message=="roll back staging")
    );
    assert_eq!(
        world.resource::<SceneManager>().entities(dest).unwrap(),
        &members
    );
    let ledger = world.resource::<PartitionChunkLedger>();
    assert_eq!(ledger.snapshot(), before);
    assert!(
        ledger
            .active_placement(before.persistent_world[0].placement)
            .is_none()
    );
    assert_eq!(ledger.live_entity_count(b), 1);
    assert_eq!(
        world
            .resource::<AssetServer>()
            .leases()
            .lease_count(product),
        leases
    );
    assert!(world.iter_entities().all(|e| {
        e.get::<PersistentWorldMember>().is_none()
            && e.get::<EntityIdentity>()
                .is_none_or(|identity| members.contains_key(&identity.0))
    }));
    world
        .resource_mut::<PartitionEntityStateAppliers>()
        .unregister("stage");
    assert_eq!(
        SceneManager::spawn_persistent_world_from_ledger(world)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn public_identity_is_checked_after_flush_for_authored_and_persistent_rows() {
    let snapshot = saved_hierarchy(true);
    for replace in [false, true] {
        let corrupt = move |world: &mut nara_ecs::World, entity: nara_ecs::Entity| {
            world.commands().queue(move |world: &mut nara_ecs::World| {
                if replace {
                    world
                        .entity_mut(entity)
                        .insert(EntityIdentity(entity_uuid(87, 1)));
                } else {
                    world.entity_mut(entity).remove::<EntityIdentity>();
                }
            });
        };
        let mut app = base_app(hierarchy_source(true));
        let world = app.world_mut().unwrap();
        world.insert_resource(PartitionChunkLedger::try_from_snapshot(snapshot.clone()).unwrap());
        world
            .resource_mut::<PartitionEntityStateAppliers>()
            .register("identity", move |world, e, _| {
                corrupt(world, e);
                Ok(())
            });
        assert!(matches!(
            SceneManager::spawn_persistent_world_from_ledger(world),
            Err(SceneError::ActivationCancelled { .. })
        ));
        assert_eq!(
            world.resource::<PartitionChunkLedger>().snapshot(),
            snapshot
        );
        assert!(
            world
                .iter_entities()
                .all(|e| e.get::<PersistentWorldMember>().is_none())
        );
        let b = RegionId::new(asset_id(85), [1, 0, 0]);
        world
            .resource_mut::<ScenePrePublishHooks>()
            .register("identity", move |world, _, rows| {
                corrupt(world, rows[&entity_uuid(85, 1)]);
                Ok(())
            });
        let id = world.resource_mut::<SceneManager>().load_region_scene(b);
        until(&mut app, |app| {
            app.world()
                .resource::<SceneManager>()
                .state(id)?
                .is_failed()
                .then_some(())
        });
        assert_eq!(
            app.world()
                .resource::<PartitionChunkLedger>()
                .active_instance(b),
            None
        );
        assert!(
            app.world()
                .iter_entities()
                .all(|e| e.get::<SceneMember>().is_none())
        );
    }
}

#[test]
fn late_ledger_replaces_manual_rows_only_after_admission() {
    let mut app = late_ledger_app();
    let region = RegionId::new(asset_id(41), [2, -1, 0]);
    let mut ledger = PartitionChunkLedger::new();
    let world = app.world_mut().unwrap();
    let rows = [1, 2].map(|slot| (entity_uuid(41, slot), world.spawn_empty().id()));
    let report = ledger.reconcile_chunk(
        world,
        nara_scene::ChunkCoord2d::new(2, -1),
        region.scene,
        nara_scene::SceneInstanceId::from_raw(9999),
        &rows,
    );
    assert_eq!(report.spawned_fresh, 2);
    let key = load_ready_region(&mut app, region);
    let world = app.world_mut().unwrap();
    world.insert_resource(ledger);
    let reports = PartitionChunkLedger::reconcile_world(world);
    assert_eq!(reports[0].duplicates_prevented, 2);
    assert!(
        rows.iter()
            .all(|&(_, entity)| world.get_entity(entity).is_err())
    );
    assert_region_bindings(&app, key);
}

#[test]
fn late_ledger_skips_dead_rows() {
    let mut app = late_ledger_app();
    let region = RegionId::new(asset_id(41), [2, -1, 0]);
    let key = load_ready_region(&mut app, region);
    let world = app.world_mut().unwrap();
    let uuid = entity_uuid(41, 1);
    let dead = world
        .resource::<SceneManager>()
        .entities(key.instance)
        .unwrap()[&uuid];
    assert!(world.despawn(dead));
    world.init_resource::<PartitionChunkLedger>();
    assert_eq!(
        PartitionChunkLedger::reconcile_world(world)[0].spawned_fresh,
        1
    );
    let ledger = world.resource::<PartitionChunkLedger>();
    assert_eq!(ledger.live_entity_count(region), 1);
    assert_eq!(ledger.live_entity(region, uuid), None);
    assert_eq!(
        ledger.active_placement(PersistentPlacementId::new(region, uuid)),
        None
    );
}

#[test]
fn retired_loading_mismatched_and_manual_calls_cannot_displace_ready_regions() {
    let mut app = late_ledger_app();
    let region = RegionId::new(asset_id(41), [2, -1, 0]);
    let old = load_ready_region(&mut app, region);
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<SceneManager>()
        .despawn_scene(old.instance);
    // The entry may still say Ready after the region index has released it.
    let mut ledger = PartitionChunkLedger::new();
    let queued = ledger.reconcile_chunk(
        world,
        nara_scene::ChunkCoord2d::new(2, -1),
        region.scene,
        old.instance,
        &[],
    );
    assert_eq!(
        queued.refusal,
        Some(nara_scene::PartitionLedgerError::InvalidActivation)
    );
    assert_eq!(ledger.revision(), 0);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(old.instance)
            .is_none()
            .then_some(())
    });
    let current = load_ready_region(&mut app, region);
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    assert_eq!(PartitionChunkLedger::reconcile_world(world).len(), 1);
    let loading = world
        .resource_mut::<SceneManager>()
        .load_region_scene(RegionId::new(region.scene, [3, -1, 0]));
    world.resource_scope(|world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
        let revision = ledger.revision();
        for (instance, x) in [
            (old.instance, 2),
            (old.instance, 4),
            (loading, 3),
            (loading, 2),
            (current.instance, 3),
            (nara_scene::SceneInstanceId::from_raw(9999), 2),
        ] {
            let report = ledger.reconcile_chunk(
                world,
                nara_scene::ChunkCoord2d::new(x, -1),
                region.scene,
                instance,
                &[],
            );
            assert_eq!(
                report.refusal,
                Some(nara_scene::PartitionLedgerError::InvalidActivation)
            );
            assert_eq!(ledger.revision(), revision);
        }
    });
    assert_region_bindings(&app, current);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_region_bindings(&app, current);
}

#[test]
fn split_then_rejoin_transfers_source_lease_and_each_independent_record() {
    let [a, b, c] = [91, 92, 93].map(|id| RegionId::new(asset_id(id), [i32::from(id), 0, 0]));
    let mut source = multi_entity_doc(a.scene, 91, 2, 0.);
    source.entities[1].parent = Some(entity_uuid(91, 1));
    let mut app = base_app(build_source(vec![
        (a.scene, source),
        (b.scene, multi_entity_doc(b.scene, 92, 1, 0.)),
        (c.scene, multi_entity_doc(c.scene, 93, 1, 0.)),
    ]));
    app.world_mut()
        .unwrap()
        .init_resource::<PartitionChunkLedger>();
    let [first, second, third] = [a, b, c].map(|r| load_ready(&mut app, r));
    let world = app.world_mut().unwrap();
    let [root, child] = [1, 2].map(|index| {
        world.resource::<SceneManager>().entities(first).unwrap()[&entity_uuid(91, index)]
    });
    SceneManager::migrate_entity_ownership(world, root, MigrationTarget::Scene(second)).unwrap();
    SceneManager::migrate_entity_ownership(world, child, MigrationTarget::Scene(third)).unwrap();
    world.resource_mut::<SceneManager>().despawn_scene(first);
    world.resource_mut::<SceneManager>().despawn_scene(second);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(a.scene))
    );
    assert!(
        !world
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(b.scene))
    );
    let holder = world.resource::<SceneManager>().entities(third).unwrap()[&entity_uuid(93, 1)];
    world.entity_mut(child).insert(ChildOf(holder));
    SceneManager::migrate_entity_ownership(world, holder, MigrationTarget::PersistentWorld)
        .unwrap();
    let child_id = PersistentPlacementId::new(a, entity_uuid(91, 2));
    let ledger = world.resource::<PartitionChunkLedger>();
    assert!(ledger.inbound_record(c, child_id).is_none());
    assert!(ledger.persistent_world_record(child_id).is_some());
    ledger.snapshot().validate().unwrap();
    world.resource_scope(|world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
        assert!(ledger.despawn_and_record_region(world, c, entity_uuid(93, 1)));
        assert!(ledger.is_despawned(a, child_id.entity));
        assert!(ledger.persistent_world_record(child_id).is_none());
        ledger.snapshot().validate().unwrap();
    });
}

#[test]
fn migration_revalidates_after_detach_and_excludes_separate_persistent_owners() {
    use nara_ecs::{Commands, On, bevy_ecs::lifecycle::Remove};
    let region = RegionId::new(asset_id(94), [0; 3]);
    let mut app = base_app(build_source(vec![(
        region.scene,
        multi_entity_doc(region.scene, 94, 1, 0.),
    )]));
    let dest = load_ready(&mut app, region);
    let world = app.world_mut().unwrap();
    let [a, b] = [1, 2].map(|i| {
        world
            .spawn((EntityIdentity(entity_uuid(95, i)), Transform::IDENTITY))
            .id()
    });
    for e in [a, b] {
        SceneManager::migrate_entity_ownership(world, e, MigrationTarget::PersistentWorld).unwrap();
    }
    world.entity_mut(b).insert(ChildOf(a));
    let receipt =
        SceneManager::migrate_entity_ownership(world, a, MigrationTarget::Scene(dest)).unwrap();
    assert_eq!(receipt.migrated_entities, [a]);
    assert!(
        world
            .resource::<SceneManager>()
            .is_persistent_world_entity(b)
    );
    let parent = world.spawn(Transform::IDENTITY).id();
    let root = world.spawn((Transform::IDENTITY, ChildOf(parent))).id();
    world.add_observer(move |event: On<Remove<ChildOf>>, mut commands: Commands| {
        if event.entity == root {
            commands.entity(root).despawn();
        }
    });
    assert!(
        SceneManager::migrate_entity_ownership(world, root, MigrationTarget::PersistentWorld)
            .is_err()
    );
    assert!(
        !world
            .resource::<SceneManager>()
            .is_persistent_world_entity(root)
    );
}

#[test]
fn pending_inbound_uses_replaced_template_without_losing_the_current_ack() {
    let a = RegionId::new(asset_id(96), [0; 3]);
    let b = RegionId::new(asset_id(97), [1, 0, 0]);
    let mut app = base_app(build_source(vec![
        (a.scene, multi_entity_doc(a.scene, 96, 1, 0.)),
        (b.scene, multi_entity_doc(b.scene, 97, 1, 0.)),
    ]));
    app.world_mut()
        .unwrap()
        .init_resource::<PartitionChunkLedger>();
    let [source, destination] = [a, b].map(|region| load_ready(&mut app, region));
    let world = app.world_mut().unwrap();
    let uuid = entity_uuid(96, 1);
    let entity = world.resource::<SceneManager>().entities(source).unwrap()[&uuid];
    SceneManager::migrate_entity_ownership(world, entity, MigrationTarget::Scene(destination))
        .unwrap();
    world
        .resource_mut::<SceneManager>()
        .despawn_scene(destination);
    until(&mut app, |app| {
        app.world().get_entity(entity).is_err().then_some(())
    });
    let world = app.world_mut().unwrap();
    let handle = nara_asset::load_asset_sync::<SceneAsset>(world, a.scene).unwrap();
    world
        .resource_mut::<SceneActivationGate>()
        .register_publish_participant("pause");
    let next = world.resource_mut::<SceneManager>().load_region_scene(b);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(next)?
            .is_pending_publish()
            .then_some(())
    });
    let world = app.world_mut().unwrap();
    let key = SceneActivationKey::new(
        b,
        next,
        world.resource::<SceneManager>().generation(next).unwrap(),
    );
    let attempt = world
        .resource::<SceneActivationGate>()
        .publish_attempt(key)
        .unwrap();
    let mut replacement = multi_entity_doc(a.scene, 96, 1, 0.);
    replacement.entities[0].set(&NpcTag { tier: 777 }).unwrap();
    let bytes = cook_flattened_scene(&replacement, &catalog())
        .unwrap()
        .bytes;
    // Publish both the slot and version. A raw store insert invalidates residency and
    // correctly causes a reload from the original archive on the next asset tick.
    world.resource_scope(
        |world, mut assets: nara_ecs::Mut<nara_asset::Assets<SceneAsset>>| {
            world.resource_scope(
                |world, mut states: nara_ecs::Mut<nara_asset::AssetStates>| {
                    assets
                        .commit_loaded(
                            handle,
                            SceneAsset::from_cooked(bytes).unwrap(),
                            &mut states,
                            &mut world.resource_mut::<nara_asset::AssetEvents>(),
                        )
                        .unwrap();
                },
            );
        },
    );
    assert!(nara_asset::is_runtime_asset_resident(world, handle.id()));
    assert!(
        world
            .resource_mut::<SceneActivationGate>()
            .ack_publish_attempt(key, attempt, "pause")
    );
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(next)?
            .is_ready()
            .then_some(())
    });
    let world = app.world();
    let entity = world.resource::<SceneManager>().entities(next).unwrap()[&uuid];
    assert_eq!(world.get::<NpcTag>(entity), Some(&NpcTag { tier: 777 }));
}

#[cfg(all(feature = "hot-reload", any(unix, windows)))]
#[test]
fn region_reload_plan_refuses_both_replacement_policies() {
    use nara_scene::{
        HotReloadInstanceDecision, HotReloadInstancePolicy, SceneHotReloadCoordinator,
    };
    let region = RegionId::new(asset_id(98), [0; 3]);
    let doc = multi_entity_doc(region.scene, 98, 1, 0.);
    let asset =
        SceneAsset::from_cooked(cook_flattened_scene(&doc, &catalog()).unwrap().bytes).unwrap();
    let mut app = base_app(build_source(vec![(region.scene, doc)]));
    let instance = load_ready(&mut app, region);
    let mut coordinator = SceneHotReloadCoordinator::default();
    for policy in [
        HotReloadInstancePolicy::RebuildInstance,
        HotReloadInstancePolicy::PreserveSnapshot,
    ] {
        coordinator.set_policy(instance, policy);
        let plan = coordinator.plan_hot_reload_impact(app.world(), region.scene, 2, &asset);
        assert!(
            matches!(plan.decisions.as_slice(),[HotReloadInstanceDecision::Rejected {instance:id,..}] if *id==instance)
        );
    }
}

#[test]
fn detached_persistent_survivor_keeps_lease_and_can_migrate() {
    assert_persistent_survivor(false);
}

#[test]
fn returning_persistent_root_preserves_detached_survivor() {
    assert_persistent_survivor(true);
}

fn assert_persistent_survivor(round_trip: bool) {
    let a = RegionId::new(asset_id(66), [0; 3]);
    let b = RegionId::new(asset_id(67), [1, 0, 0]);
    let mut doc = multi_entity_doc(a.scene, 66, 2, 0.);
    doc.entities[1].parent = Some(entity_uuid(66, 1));
    let mut app = base_app(build_source(vec![
        (a.scene, doc),
        (b.scene, multi_entity_doc(b.scene, 67, 1, 0.)),
    ]));
    app.world_mut()
        .unwrap()
        .init_resource::<PartitionChunkLedger>();
    let ia = load_ready(&mut app, a);
    let ib = load_ready(&mut app, b);
    let world = app.world_mut().unwrap();
    let [root, child] = [1, 2]
        .map(|slot| world.resource::<SceneManager>().entities(ia).unwrap()[&entity_uuid(66, slot)]);
    SceneManager::migrate_entity_ownership(world, root, MigrationTarget::PersistentWorld).unwrap();
    world.entity_mut(child).remove::<ChildOf>();
    if round_trip {
        SceneManager::migrate_entity_ownership(world, root, MigrationTarget::Scene(ib)).unwrap();
        SceneManager::migrate_entity_ownership(world, root, MigrationTarget::PersistentWorld)
            .unwrap();
    }
    world.despawn(root);
    world.resource_mut::<SceneManager>().despawn_scene(ia);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(ia)
            .is_none()
            .then_some(())
    });
    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource::<SceneManager>()
            .is_persistent_world_entity(child)
    );
    assert!(
        world
            .resource::<AssetServer>()
            .leases()
            .is_leased(AssetProductRef::primary(a.scene))
    );
    SceneManager::migrate_entity_ownership(world, child, MigrationTarget::Scene(ib)).unwrap();
}

#[test]
fn rejected_publish_attempt_leaves_ledger_untouched() {
    let region = RegionId::new(asset_id(88), [0; 3]);
    let mut app = base_app(build_source(vec![(
        region.scene,
        multi_entity_doc(region.scene, 88, 1, 0.),
    )]));
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    world
        .resource_mut::<SceneActivationGate>()
        .register_lifecycle_reader("reader");
    world
        .resource_mut::<ScenePrePublishHooks>()
        .register("cancel", move |world, ctx, _| {
            world
                .resource_mut::<SceneActivationGate>()
                .abort(SceneActivationKey::new(
                    region,
                    ctx.instance,
                    ctx.generation,
                ));
            Ok(())
        });
    let id = world
        .resource_mut::<SceneManager>()
        .load_region_scene(region);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(id)?
            .is_pending_publish()
            .then_some(())
    });
    let world = app.world_mut().unwrap();
    let before = world.resource::<PartitionChunkLedger>().snapshot();
    let key = SceneActivationKey::new(
        region,
        id,
        world.resource::<SceneManager>().generation(id).unwrap(),
    );
    assert!(
        world
            .resource_mut::<SceneActivationGate>()
            .ack_publish(key, "reader")
    );
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(id)?
            .is_failed()
            .then_some(())
    });
    let ledger = app.world().resource::<PartitionChunkLedger>();
    assert_eq!(ledger.chunk_visit_count(region), 0);
    assert_eq!(ledger.active_instance(region), None);
    assert_eq!(ledger.snapshot(), before);
}

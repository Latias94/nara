#![cfg(all(feature = "scene-cooked", feature = "save"))]

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nara::{
    app::App,
    asset::{
        AssetAppExt, AssetPlugin, RuntimeAssetSource,
        cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak},
    },
    core::{AssetId, EntityUuid, Vec3},
    ecs::{ChildOf, Component, Resource},
    reflect::{ComponentRegistryPlugin, Schema},
    save::{
        MemorySaveBackend, SaveOperationId, SaveSlotKey, SaveStore, decode_typed_snapshot,
        round_trip_typed_snapshot,
    },
    scene::{
        ChunkEntityPersistedState, EntityIdentity, MigrationTarget, Name, PartitionChunkLedger,
        PartitionEntityStateAppliers, PartitionLedgerSnapshot, PersistentPlacementId, RegionId,
        RegisterSceneComponent, SceneLoadState, SceneManager, ScenePlugin, WorldPartitionPlugin,
        spatial::{SpatialPlugin, Transform},
    },
};

#[derive(Component, Schema, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[schema(crate = "nara::reflect", id = "test.nsav.DoorState", version = 1)]
struct DoorState {
    open: bool,
}

#[derive(Resource, Default)]
struct SpawnLog(Vec<EntityUuid>);

fn asset_id(tag: u8) -> AssetId {
    format!("0193fa00-1111-7000-8000-0000000000{tag:02x}")
        .parse()
        .unwrap()
}

fn entity_uuid(scene_tag: u8, slot: u8) -> EntityUuid {
    format!("0193fa00-2222-7000-8000-00000000{scene_tag:02x}{slot:02x}")
        .parse()
        .unwrap()
}

fn type_hash(component_id: &str) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nara.nscn.component-id.v1\0");
    hasher.update(component_id.as_bytes());
    u64::from_le_bytes(*hasher.finalize().as_bytes().first_chunk().unwrap())
}

fn schema_digest<'a>(columns: impl IntoIterator<Item = (u64, &'a [u8; 32])>) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nara.nscn.schema-set.v1\0");
    for (th, sh) in columns {
        hasher.update(&th.to_le_bytes());
        hasher.update(sh);
    }
    *hasher.finalize().as_bytes().first_chunk().unwrap()
}

struct CookedColumnInput {
    type_hash: u64,
    schema_hash: [u8; 32],
    rows: Vec<(usize, Vec<u8>)>,
}

impl CookedColumnInput {
    fn of<T: Schema>(rows: Vec<(usize, &T)>) -> Self {
        let schema = T::type_schema().unwrap();
        let encoded_rows = rows
            .into_iter()
            .map(|(slot, value)| (slot, value.encode_postcard().unwrap()))
            .collect();
        Self {
            type_hash: type_hash(T::COMPONENT_ID),
            schema_hash: *schema.postcard_schema_hash().as_bytes(),
            rows: encoded_rows,
        }
    }
}

/// Encodes a minimal valid NSCN v1 payload directly from public `Schema` postcard codecs so this
/// root integration test runs under `--features full-3d` without requiring `scene-cook`.
fn encode_nscn_v1(
    entities: &[(EntityUuid, Option<usize>)],
    mut columns: Vec<CookedColumnInput>,
) -> Vec<u8> {
    columns.sort_by_key(|c| c.type_hash);
    let digest = schema_digest(columns.iter().map(|c| (c.type_hash, &c.schema_hash)));

    let mut out = Vec::new();
    out.extend_from_slice(b"NSCN");
    out.extend_from_slice(&1u16.to_le_bytes()); // version 1
    out.extend_from_slice(&0u16.to_le_bytes()); // flags 0
    out.extend_from_slice(&(entities.len() as u32).to_le_bytes());
    out.extend_from_slice(&(columns.len() as u32).to_le_bytes());
    out.extend_from_slice(&digest);
    out.extend_from_slice(&0u32.to_le_bytes()); // immediate deps
    out.extend_from_slice(&0u32.to_le_bytes()); // deferred deps

    for &(uuid, parent) in entities {
        out.extend_from_slice(uuid.as_uuid().as_bytes());
        let parent_idx = parent.map_or(-1i32, |idx| idx as i32);
        out.extend_from_slice(&parent_idx.to_le_bytes());
    }
    for col in columns {
        let mut col_bytes = Vec::new();
        for (slot, payload) in &col.rows {
            col_bytes.extend_from_slice(&(*slot as u32).to_le_bytes());
            col_bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            col_bytes.extend_from_slice(payload);
        }
        out.extend_from_slice(&col.type_hash.to_le_bytes());
        out.extend_from_slice(&col.schema_hash);
        out.extend_from_slice(&(col.rows.len() as u32).to_le_bytes());
        out.extend_from_slice(&(col_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&col_bytes);
    }
    out.extend_from_slice(&0u32.to_le_bytes()); // animation scopes
    out.extend_from_slice(&0u32.to_le_bytes()); // animation players
    out
}

fn build_world_source(
    scene_a: AssetId,
    scene_b: AssetId,
    chest: EntityUuid,
    door: EntityUuid,
    npc: EntityUuid,
    sword: EntityUuid,
    b_anchor: EntityUuid,
) -> RuntimeAssetSource {
    let mut entities_a = vec![
        (chest, None),
        (door, None),
        (npc, None),
        (sword, Some(2)), // Child of npc (slot 2)
    ];
    // Ensure strictly ascending UUID order (our slot tags 1,2,3,4 guarantee this!).
    assert!(entities_a.windows(2).all(|w| w[0].0 < w[1].0));

    let bytes_a = encode_nscn_v1(
        &entities_a,
        vec![
            CookedColumnInput::of::<Name>(vec![
                (0, &Name::new("LootChest")),
                (1, &Name::new("CastleDoor")),
                (2, &Name::new("TravelerNpc")),
                (3, &Name::new("NpcSword")),
            ]),
            CookedColumnInput::of::<Transform>(vec![
                (0, &Transform::from_xyz(4.0, 0.0, 0.0)),
                (1, &Transform::from_xyz(8.0, 0.0, 0.0)),
                (2, &Transform::from_xyz(12.0, 1.0, 0.0)),
                (3, &Transform::from_xyz(0.0, 1.0, 0.25)),
            ]),
            CookedColumnInput::of::<DoorState>(vec![(1, &DoorState { open: false })]),
        ],
    );

    let entities_b = vec![(b_anchor, None)];
    let bytes_b = encode_nscn_v1(
        &entities_b,
        vec![
            CookedColumnInput::of::<Name>(vec![(0, &Name::new("RegionBAnchor"))]),
            CookedColumnInput::of::<Transform>(vec![(0, &Transform::from_xyz(256.0, 0.0, 512.0))]),
        ],
    );
    let _ = &mut entities_a;

    let inputs = [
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
    ];
    RuntimeAssetSource::from_npak_archive(Arc::new(
        NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap(),
    ))
}

fn boot_app(source: RuntimeAssetSource, ledger: PartitionChunkLedger) -> App {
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
    app.set_asset_source(source).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(ledger);
    world.init_resource::<SpawnLog>();
    world
        .resource_mut::<PartitionEntityStateAppliers>()
        .register_component::<DoorState>("door_open", |door, ctx| {
            if ctx.state.get("open").map(String::as_str) == Some("true") {
                door.open = true;
            }
            Ok(())
        });
    world
        .register_component_hooks::<EntityIdentity>()
        .on_add(|mut world, ctx| {
            let uuid = world.get::<EntityIdentity>(ctx.entity).unwrap().0;
            world.resource_mut::<SpawnLog>().0.push(uuid);
        });
    app
}

fn until<T>(app: &mut App, mut check: impl FnMut(&App) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if let Some(val) = check(app) {
            return val;
        }
        assert!(Instant::now() < deadline, "region load did not settle");
        std::thread::yield_now();
    }
}

#[test]
fn nsav_v1_round_trip_restores_despawned_mutated_and_migrated_in_both_a_first_and_b_first_orders() {
    let scene_a = asset_id(1);
    let scene_b = asset_id(2);
    let region_a = RegionId::new(scene_a, [0, 0, -1]);
    let region_b = RegionId::new(scene_b, [1, 0, 2]);
    let chest = entity_uuid(1, 1);
    let door = entity_uuid(1, 2);
    let npc = entity_uuid(1, 3);
    let sword = entity_uuid(1, 4);
    let b_anchor = entity_uuid(2, 1);
    let npc_placement = PersistentPlacementId::new(region_a, npc);
    let migrated_pos = Vec3::new(275.5, 4.0, 512.25);

    let source = build_world_source(scene_a, scene_b, chest, door, npc, sword, b_anchor);

    // Phase 1: Play in live world -> loot Chest, open Door, mutate & migrate NPC+Sword A -> B,
    // unload BOTH A and B, and commit PartitionLedgerSnapshot through NSAV v1 SaveStore!
    let nsav_bytes = {
        let mut app = boot_app(source.clone(), PartitionChunkLedger::new());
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

        let npc_entity = {
            let world = app.world_mut().unwrap();
            let npc_e = world.resource::<SceneManager>().entities(inst_a).unwrap()[&npc];
            world.resource_scope(|world, mut ledger: nara::ecs::Mut<PartitionChunkLedger>| {
                assert!(ledger.despawn_and_record_region(world, region_a, chest));
                ledger.record_region_mutated_in_world(world, region_a, door, "open", "true");
                ledger.record_region_mutated_in_world(world, region_a, npc, "dialog", "met");
            });
            npc_e
        };

        SceneManager::migrate_entity_ownership(
            app.world_mut().unwrap(),
            npc_entity,
            MigrationTarget::Scene(inst_b),
        )
        .unwrap();
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(npc_entity)
            .unwrap()
            .translation = migrated_pos;

        // Unload BOTH regions BEFORE saving!
        {
            let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
            m.despawn_scene(inst_a);
            m.despawn_scene(inst_b);
        }
        until(&mut app, |app| {
            let m = app.world().resource::<SceneManager>();
            (m.state(inst_a).is_none() && m.state(inst_b).is_none()).then_some(())
        });

        let snapshot = app.world().resource::<PartitionChunkLedger>().snapshot();

        // 1. Direct NSAV v1 round-trip helper.
        let direct = round_trip_typed_snapshot(&snapshot).unwrap();
        assert_eq!(direct, snapshot);

        // 2. Full SaveStore::<MemorySaveBackend> NSAV v1 slot commit + load!
        let store = SaveStore::with_backend(MemorySaveBackend::default());
        let key = SaveSlotKey::new("world_partition_slot").unwrap();
        let bytes = SaveStore::<MemorySaveBackend>::encode_snapshot(&snapshot).unwrap();
        nara::app::tasks::block_on(async {
            let receipt = store
                .commit_async(&key, None, SaveOperationId(42), &snapshot)
                .await
                .unwrap();
            let loaded = store
                .load_async::<PartitionLedgerSnapshot>(&key)
                .await
                .unwrap();
            assert_eq!(loaded.revision, Some(receipt.revision));
            assert_eq!(loaded.value, Some(snapshot));
        });
        bytes
    };

    // Phase 2: Reload in BOTH orders (A-first AND B-first) in completely fresh Apps!
    for b_first in [false, true] {
        let decoded = decode_typed_snapshot::<PartitionLedgerSnapshot>(&nsav_bytes).unwrap();
        let restored_ledger = PartitionChunkLedger::try_from_snapshot(decoded).unwrap();
        let mut app = boot_app(source.clone(), restored_ledger);

        let load_order = if b_first {
            [region_b, region_a]
        } else {
            [region_a, region_b]
        };

        let mut loaded_instances = Vec::new();
        for region in load_order {
            let inst = app
                .world_mut()
                .unwrap()
                .resource_mut::<SceneManager>()
                .load_region_scene(region);
            until(&mut app, |app| {
                (app.world().resource::<SceneManager>().state(inst) == Some(&SceneLoadState::Ready))
                    .then_some(())
            });
            loaded_instances.push((region, inst));

            if region == region_b {
                // Immediately on first Ready frame of B (even when A has NEVER been loaded!),
                // NPC + child Sword are live ONCE at exact world pose with "dialog" == "met"!
                let world = app.world();
                let npc_e = world
                    .resource::<PartitionChunkLedger>()
                    .live_placement_entity(npc_placement)
                    .expect("migrated NPC must be live when Region B is Ready");
                let t = world.get::<Transform>(npc_e).unwrap();
                assert!(
                    t.translation.abs_diff_eq(migrated_pos, 1e-3),
                    "b_first={b_first}: expected migrated pose {migrated_pos:?}, got {:?}",
                    t.translation
                );
                assert_eq!(
                    world
                        .get::<ChunkEntityPersistedState>(npc_e)
                        .unwrap()
                        .state
                        .get("dialog")
                        .map(String::as_str),
                    Some("met")
                );
                let sword_e = world.resource::<SceneManager>().entities(inst).unwrap()[&sword];
                assert_eq!(
                    world.get::<ChildOf>(sword_e).map(ChildOf::parent),
                    Some(npc_e)
                );
            } else {
                // Immediately on first Ready frame of A: Chest NEVER spawned, Door already open!
                let world = app.world();
                let door_e = world.resource::<SceneManager>().entities(inst).unwrap()[&door];
                assert!(
                    world.get::<DoorState>(door_e).unwrap().open,
                    "b_first={b_first}: Door must be open on very first Ready frame (0 pop-in)"
                );
            }
        }

        // Verify global invariants after BOTH regions are resident:
        // - 0 spawns of looted Chest ever observed
        // - Exactly 1 live NPC and 1 live child Sword (ZERO loss, ZERO duplication!)
        let world = app.world();
        assert!(
            !world.resource::<SpawnLog>().0.contains(&chest),
            "b_first={b_first}: looted Chest must NEVER be spawned"
        );
        let npc_count = world
            .iter_entities()
            .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(npc)))
            .count();
        let sword_count = world
            .iter_entities()
            .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(sword)))
            .count();
        assert_eq!(
            npc_count, 1,
            "b_first={b_first}: NPC must exist exactly once"
        );
        assert_eq!(
            sword_count, 1,
            "b_first={b_first}: NPC child Sword must exist exactly once"
        );
    }
}

#[test]
fn nsav_v1_inbound_subtree_restoration_never_resurrects_despawned_or_duplicates_migrated_children()
{
    let scene_a = asset_id(11);
    let scene_b = asset_id(12);
    let scene_c = asset_id(13);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);
    let region_c = RegionId::new(scene_c, [2, 0, 0]);

    let npc = entity_uuid(11, 1);
    let sword = entity_uuid(11, 2);
    let shield = entity_uuid(11, 3);
    let cape = entity_uuid(11, 4);
    let b_anchor = entity_uuid(12, 1);
    let c_anchor = entity_uuid(13, 1);
    let npc_placement = PersistentPlacementId::new(region_a, npc);
    let shield_placement = PersistentPlacementId::new(region_a, shield);

    let bytes_a = encode_nscn_v1(
        &[
            (npc, None),
            (sword, Some(0)),
            (shield, Some(0)),
            (cape, Some(0)),
        ],
        vec![
            CookedColumnInput::of::<Name>(vec![
                (0, &Name::new("HeroNpc")),
                (1, &Name::new("DespawnedSword")),
                (2, &Name::new("MigratedShield")),
                (3, &Name::new("KeptCape")),
            ]),
            CookedColumnInput::of::<Transform>(vec![
                (0, &Transform::from_xyz(10.0, 0.0, 0.0)),
                (1, &Transform::from_xyz(1.0, 0.0, 0.0)),
                (2, &Transform::from_xyz(-1.0, 0.0, 0.0)),
                (3, &Transform::from_xyz(0.0, 1.0, 0.0)),
            ]),
        ],
    );
    let bytes_b = encode_nscn_v1(
        &[(b_anchor, None)],
        vec![
            CookedColumnInput::of::<Name>(vec![(0, &Name::new("BAnchor"))]),
            CookedColumnInput::of::<Transform>(vec![(0, &Transform::from_xyz(100.0, 0.0, 0.0))]),
        ],
    );
    let bytes_c = encode_nscn_v1(
        &[(c_anchor, None)],
        vec![
            CookedColumnInput::of::<Name>(vec![(0, &Name::new("CAnchor"))]),
            CookedColumnInput::of::<Transform>(vec![(0, &Transform::from_xyz(200.0, 0.0, 0.0))]),
        ],
    );
    let inputs = [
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
    ];
    let source = RuntimeAssetSource::from_npak_archive(Arc::new(
        NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap(),
    ));

    // Phase 1: Migrate NPC + children A -> B, then despawn Sword (using current region B!),
    // independently migrate Shield B -> C, unload all regions, and persist via NSAV v1!
    let nsav_bytes = {
        let mut app = boot_app(source.clone(), PartitionChunkLedger::new());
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
            (entities[&npc], entities[&shield])
        };

        // Migrate NPC + Sword + Shield + Cape A -> B.
        SceneManager::migrate_entity_ownership(
            app.world_mut().unwrap(),
            npc_e,
            MigrationTarget::Scene(inst_b),
        )
        .unwrap();

        // Despawn Sword while in B (using current region_b!).
        {
            let world = app.world_mut().unwrap();
            world.resource_scope(|world, mut ledger: nara::ecs::Mut<PartitionChunkLedger>| {
                assert!(ledger.despawn_and_record_region(world, region_b, sword));
            });
        }

        // Independently migrate Shield B -> C!
        SceneManager::migrate_entity_ownership(
            app.world_mut().unwrap(),
            shield_e,
            MigrationTarget::Scene(inst_c),
        )
        .unwrap();

        // Unload all regions and encode NSAV v1 snapshot.
        {
            let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
            m.despawn_scene(inst_a);
            m.despawn_scene(inst_b);
            m.despawn_scene(inst_c);
        }
        until(&mut app, |app| {
            let m = app.world().resource::<SceneManager>();
            (m.state(inst_a).is_none() && m.state(inst_b).is_none() && m.state(inst_c).is_none())
                .then_some(())
        });

        let snapshot = app.world().resource::<PartitionChunkLedger>().snapshot();
        SaveStore::<MemorySaveBackend>::encode_snapshot(&snapshot).unwrap()
    };

    // Phase 2: Reload in both B-first and C-first orders from NSAV v1!
    for load_order in [
        [region_b, region_c, region_a],
        [region_c, region_b, region_a],
    ] {
        let decoded = decode_typed_snapshot::<PartitionLedgerSnapshot>(&nsav_bytes).unwrap();
        let ledger = PartitionChunkLedger::try_from_snapshot(decoded).unwrap();
        let mut app = boot_app(source.clone(), ledger);

        for region in load_order {
            let inst = app
                .world_mut()
                .unwrap()
                .resource_mut::<SceneManager>()
                .load_region_scene(region);
            until(&mut app, |app| {
                (app.world().resource::<SceneManager>().state(inst) == Some(&SceneLoadState::Ready))
                    .then_some(())
            });
        }

        let world = app.world();
        assert!(
            !world.resource::<SpawnLog>().0.contains(&sword),
            "despawned Sword must NEVER resurrect on reload"
        );
        let count_of = |uuid: EntityUuid| {
            world
                .iter_entities()
                .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(uuid)))
                .count()
        };
        assert_eq!(count_of(npc), 1, "NPC must spawn exactly once");
        assert_eq!(count_of(cape), 1, "KeptCape must spawn exactly once");
        assert_eq!(count_of(sword), 0, "DespawnedSword must never spawn");
        assert_eq!(
            count_of(shield),
            1,
            "independently migrated Shield must spawn ONCE in C and never duplicate in B"
        );
        let npc_e = world
            .resource::<PartitionChunkLedger>()
            .live_placement_entity(npc_placement)
            .unwrap();
        let shield_e = world
            .resource::<PartitionChunkLedger>()
            .live_placement_entity(shield_placement)
            .unwrap();
        assert!(
            world.get::<ChildOf>(shield_e).is_none(),
            "independently migrated Shield in C must remain detached from NPC in B"
        );
        let cape_e = world
            .iter_entities()
            .find(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(cape)))
            .unwrap()
            .id();
        assert_eq!(
            world.get::<ChildOf>(cape_e).map(ChildOf::parent),
            Some(npc_e)
        );
    }
}

#[test]
fn t08_nsav_restores_three_levels_and_rolls_back_a_failed_grandchild() {
    let a = RegionId::new(asset_id(20), [0; 3]);
    let b = RegionId::new(asset_id(21), [1, 0, 0]);
    let ids = [1, 2, 3, 4].map(|slot| entity_uuid(20, slot));
    let placements = ids.map(|id| PersistentPlacementId::new(a, id));
    // The independent first root proves that a failure in the second record is atomic.
    let bytes = encode_nscn_v1(
        &[
            (ids[0], None),
            (ids[1], None),
            (ids[2], Some(1)),
            (ids[3], Some(2)),
        ],
        vec![
            CookedColumnInput::of::<DoorState>(
                (0..4).map(|i| (i, &DoorState { open: false })).collect(),
            ),
            CookedColumnInput::of::<Transform>((0..4).map(|i| (i, &Transform::IDENTITY)).collect()),
        ],
    );
    let empty = encode_nscn_v1(&[], vec![]);
    let source = RuntimeAssetSource::from_npak_archive(Arc::new(
        NpakArchive::from_bytes(
            encode_npak(&[
                NpakInput::new(a.scene, NpakEntryKind::Scene, &bytes, NpakCompression::None),
                NpakInput::new(b.scene, NpakEntryKind::Scene, &empty, NpakCompression::None),
            ])
            .unwrap(),
        )
        .unwrap(),
    ));
    for persistent in [false, true] {
        let mut app = boot_app(source.clone(), PartitionChunkLedger::new());
        let mut m = app.world_mut().unwrap().resource_mut::<SceneManager>();
        let (ia, ib) = (m.load_region_scene(a), m.load_region_scene(b));
        until(&mut app, |app| {
            [ia, ib]
                .into_iter()
                .all(|i| {
                    app.world().resource::<SceneManager>().state(i) == Some(&SceneLoadState::Ready)
                })
                .then_some(())
        });
        let world = app.world_mut().unwrap();
        for &id in &ids[..2] {
            let root = world.resource::<SceneManager>().entities(ia).unwrap()[&id];
            let target = if persistent {
                MigrationTarget::PersistentWorld
            } else {
                MigrationTarget::Scene(ib)
            };
            SceneManager::migrate_entity_ownership(world, root, target).unwrap();
        }
        for p in placements {
            world
                .resource_mut::<PartitionChunkLedger>()
                .try_record_placement_mutated(p, "open", "true")
                .unwrap();
        }
        for i in [ia, ib] {
            world.resource_mut::<SceneManager>().despawn_scene(i);
        }
        until(&mut app, |app| {
            [ia, ib]
                .into_iter()
                .all(|i| app.world().resource::<SceneManager>().state(i).is_none())
                .then_some(())
        });
        let snapshot = app.world().resource::<PartitionChunkLedger>().snapshot();
        let saved = SaveStore::<MemorySaveBackend>::encode_snapshot(&snapshot).unwrap();
        let decoded = decode_typed_snapshot::<PartitionLedgerSnapshot>(&saved).unwrap();
        let mut app = boot_app(
            source.clone(),
            PartitionChunkLedger::try_from_snapshot(decoded).unwrap(),
        );
        app.world_mut()
            .unwrap()
            .resource_mut::<PartitionEntityStateAppliers>()
            .register("reject", move |_, _, ctx| {
                if ctx.placement == placements[3] {
                    Err("reject grandchild".into())
                } else {
                    Ok(())
                }
            });
        for fail in [true, false] {
            let world = app.world_mut().unwrap();
            if !fail {
                world
                    .resource_mut::<PartitionEntityStateAppliers>()
                    .unregister("reject");
            }
            if persistent {
                assert_eq!(
                    SceneManager::spawn_persistent_world_from_ledger(world).is_err(),
                    fail
                );
            } else {
                let i = world.resource_mut::<SceneManager>().load_region_scene(b);
                until(&mut app, |app| {
                    let state = app.world().resource::<SceneManager>().state(i)?;
                    (state.is_failed() || state.is_ready())
                        .then(|| assert_eq!(state.is_failed(), fail))
                });
            }
            let world = app.world();
            let ledger = world.resource::<PartitionChunkLedger>();
            if fail {
                assert_eq!(ledger.snapshot(), snapshot);
            }
            for (index, p) in placements.into_iter().enumerate() {
                let live = ledger.live_placement_entity(p);
                assert_eq!(live.is_none(), fail);
                assert_eq!(
                    world
                        .iter_entities()
                        .filter(|e| e.get::<EntityIdentity>() == Some(&EntityIdentity(p.entity)))
                        .count(),
                    usize::from(!fail)
                );
                if let Some(e) = live {
                    assert!(world.get::<DoorState>(e).unwrap().open);
                    assert_eq!(
                        world.get::<ChildOf>(e).map(ChildOf::parent),
                        if index >= 2 {
                            ledger.live_placement_entity(placements[index - 1])
                        } else {
                            None
                        }
                    );
                }
            }
        }
    }
}

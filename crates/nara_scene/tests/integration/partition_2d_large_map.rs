use nara_core::{AssetId, EntityUuid};
use nara_scene::{
    ChunkCoord2d, ChunkEntityState, PartitionChunkLedger, PartitionLedgerError,
    PartitionLedgerSnapshot,
};

fn asset_id(suffix: u8) -> AssetId {
    format!("0193f200-2222-7000-8000-0000000000{suffix:02x}")
        .parse()
        .unwrap()
}

fn entity_uuid(chunk_tag: u8, slot: u8) -> EntityUuid {
    format!("0193f200-3333-7000-8000-00000000{chunk_tag:02x}{slot:02x}")
        .parse()
        .unwrap()
}

#[test]
fn negative_2d_chunk_coordinates_use_euclidean_division_and_boundary_traversal() {
    let cases = [
        (-33, -17, (-3, -2), [15, 15]),
        (-32, -16, (-2, -1), [0, 0]),
        (-17, -1, (-2, -1), [15, 15]),
        (-16, -16, (-1, -1), [0, 0]),
        (-1, -1, (-1, -1), [15, 15]),
        (0, 0, (0, 0), [0, 0]),
        (15, 15, (0, 0), [15, 15]),
        (16, 16, (1, 1), [0, 0]),
        (31, -1, (1, -1), [15, 15]),
    ];
    for (cell_x, cell_y, (cx, cy), local) in cases {
        let (chunk, resolved_local) = ChunkCoord2d::from_cell(cell_x, cell_y, 16, 16).unwrap();
        assert_eq!(chunk, ChunkCoord2d::new(cx, cy));
        assert_eq!(resolved_local, local);
        let origin = chunk.cell_origin(16, 16).unwrap();
        assert_eq!(origin[0] + resolved_local[0] as i32, cell_x);
        assert_eq!(origin[1] + resolved_local[1] as i32, cell_y);
    }

    assert_eq!(
        ChunkCoord2d::from_world_pos(-32.0, -16.0, 16.0),
        Some(ChunkCoord2d::new(-2, -1))
    );
    assert_eq!(
        ChunkCoord2d::from_world_pos(-16.01, -0.01, 16.0),
        Some(ChunkCoord2d::new(-2, -1))
    );
    assert_eq!(
        ChunkCoord2d::from_world_pos(-16.0, -0.01, 16.0),
        Some(ChunkCoord2d::new(-1, -1))
    );
    assert_eq!(
        ChunkCoord2d::from_world_pos(-0.001, -0.001, 16.0),
        Some(ChunkCoord2d::new(-1, -1))
    );
    assert_eq!(
        ChunkCoord2d::from_world_pos(0.0, -8.0, 16.0),
        Some(ChunkCoord2d::new(0, -1))
    );
    assert_eq!(
        ChunkCoord2d::from_world_pos(16.0, -8.0, 16.0),
        Some(ChunkCoord2d::new(1, -1))
    );

    let forward = ChunkCoord2d::crossed_chunks_along([-24.0, -8.0], [24.0, -8.0], 16.0).unwrap();
    assert_eq!(
        forward,
        vec![
            ChunkCoord2d::new(-2, -1),
            ChunkCoord2d::new(-1, -1),
            ChunkCoord2d::new(0, -1),
            ChunkCoord2d::new(1, -1),
        ]
    );
    let reverse = ChunkCoord2d::crossed_chunks_along([24.0, -8.0], [-24.0, -8.0], 16.0).unwrap();
    assert_eq!(
        reverse,
        vec![
            ChunkCoord2d::new(1, -1),
            ChunkCoord2d::new(0, -1),
            ChunkCoord2d::new(-1, -1),
            ChunkCoord2d::new(-2, -1),
        ]
    );

    assert_eq!(
        ChunkCoord2d::new(-2, -1).world_bounds(16.0),
        Some(([-32.0, -16.0], [-16.0, 0.0]))
    );
    assert_eq!(ChunkCoord2d::from_cell(0, 0, 0, 16), None);
    assert_eq!(ChunkCoord2d::from_world_pos(f64::NAN, 0.0, 16.0), None);
    assert_eq!(ChunkCoord2d::from_world_pos(0.0, 0.0, 0.0), None);
}

#[test]
fn partition_ledger_binary_roundtrip_and_corruption_guards() {
    let mut ledger = PartitionChunkLedger::new();
    let negative_chunk = ChunkCoord2d::new(-2, -1);
    let positive_chunk = ChunkCoord2d::new(1, -1);
    let scene_neg = asset_id(1);
    let scene_pos = asset_id(4);
    let chest = entity_uuid(1, 1);
    let lever = entity_uuid(1, 2);
    let beacon = entity_uuid(4, 2);

    ledger.record_despawned(negative_chunk, scene_neg, chest);
    assert_eq!(
        ledger.record_mutated(negative_chunk, scene_neg, lever, "state", "pulled"),
        1
    );
    assert_eq!(
        ledger.record_mutated(negative_chunk, scene_neg, lever, "charges", "3"),
        2
    );
    assert_eq!(
        ledger.record_mutated(positive_chunk, scene_pos, beacon, "lit", "true"),
        1
    );

    let snapshot = ledger.snapshot();
    let encoded = snapshot.try_encode_bytes().unwrap();
    let decoded = PartitionLedgerSnapshot::decode_bytes(&encoded).unwrap();
    assert_eq!(decoded, snapshot);
    assert_eq!(decoded.try_encode_bytes().unwrap(), encoded);

    let restored = PartitionChunkLedger::try_from_snapshot(decoded).unwrap();
    assert!(restored.is_despawned(negative_chunk, chest));
    assert_eq!(
        restored.entity_state(negative_chunk, lever),
        Some(&ChunkEntityState::Mutated {
            revision: 2,
            state: [
                ("charges".to_owned(), "3".to_owned()),
                ("state".to_owned(), "pulled".to_owned()),
            ]
            .into_iter()
            .collect(),
        })
    );
    assert_eq!(
        restored.entity_state(positive_chunk, beacon),
        Some(&ChunkEntityState::Mutated {
            revision: 1,
            state: [("lit".to_owned(), "true".to_owned())]
                .into_iter()
                .collect(),
        })
    );

    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(b"BAD!"),
        Err(PartitionLedgerError::InvalidHeader)
    );
    let mut wrong_version = encoded.clone();
    wrong_version[4..8].copy_from_slice(&99_u32.to_le_bytes());
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&wrong_version),
        Err(PartitionLedgerError::UnsupportedVersion(99))
    );
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&encoded[..encoded.len() - 1]),
        Err(PartitionLedgerError::UnexpectedEof)
    );
    let mut trailing = encoded.clone();
    trailing.push(0xAA);
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&trailing),
        Err(PartitionLedgerError::TrailingBytes(1))
    );
}

#[cfg(feature = "serde")]
#[test]
fn partition_ledger_snapshot_roundtrips_json_and_ron() {
    let mut ledger = PartitionChunkLedger::new();
    let c_neg = ChunkCoord2d::new(-2, -1);
    let c_pos = ChunkCoord2d::new(1, -1);
    ledger.record_despawned(c_neg, asset_id(1), entity_uuid(1, 1));
    ledger.record_mutated(c_neg, asset_id(1), entity_uuid(1, 2), "lever", "down");
    ledger.record_mutated(c_pos, asset_id(4), entity_uuid(4, 2), "beacon", "lit");

    let snapshot = ledger.snapshot();
    let json = serde_json::to_string(&snapshot).unwrap();
    let from_json: PartitionLedgerSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(from_json, snapshot);

    let ron_text = ron::to_string(&snapshot).unwrap();
    let from_ron: PartitionLedgerSnapshot = ron::from_str(&ron_text).unwrap();
    assert_eq!(from_ron, snapshot);
}

#[cfg(feature = "cook")]
mod streaming_2d {
    use std::{
        collections::BTreeMap,
        sync::Arc,
        time::{Duration, Instant},
    };

    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, RuntimeAssetSource,
        cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak},
    };
    use nara_core::{AssetId, EntityUuid};
    use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
    use nara_scene::{
        ChunkCoord2d, ChunkEntityPersistedState, EntityIdentity, PartitionChunkLedger,
        PartitionLedgerSnapshot, SceneInstanceId, SceneLoadState, SceneManager, ScenePlugin,
        StreamingSource3d, WorldPartitionCell, WorldPartitionGrid, WorldPartitionPlugin,
        WorldPartitionState,
        authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
        cook::cook_flattened_scene,
        spatial::{SpatialPlugin, Transform},
    };

    use super::{asset_id, entity_uuid};

    struct ChunkSpec {
        coord: ChunkCoord2d,
        scene: AssetId,
        chest: EntityUuid,
        lever: EntityUuid,
        landmark: EntityUuid,
    }

    fn build_chunk_specs() -> [ChunkSpec; 4] {
        [(-2, -1, 1), (-1, -1, 2), (0, -1, 3), (1, -1, 4)].map(|(x, y, tag)| ChunkSpec {
            coord: ChunkCoord2d::new(x, y),
            scene: asset_id(tag),
            chest: entity_uuid(tag, 1),
            lever: entity_uuid(tag, 2),
            landmark: entity_uuid(tag, 3),
        })
    }

    fn build_source(specs: &[ChunkSpec]) -> RuntimeAssetSource {
        let schemas =
            ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap();
        let cooked: Vec<(AssetId, Vec<u8>)> = specs
            .iter()
            .map(|spec| {
                let ([min_x, min_y], _) = spec.coord.world_bounds(16.0).unwrap();
                let mut document = SceneDocument::new(spec.scene.to_string().parse().unwrap());
                for (uuid, name, dx) in [
                    (spec.chest, "Chest", 4.0_f32),
                    (spec.lever, "Lever", 8.0_f32),
                    (spec.landmark, "Landmark", 12.0_f32),
                ] {
                    let mut entity = SceneEntity::new(uuid, name);
                    entity
                        .set(&Transform::from_xyz(
                            min_x as f32 + dx,
                            min_y as f32 + 8.0,
                            0.0,
                        ))
                        .unwrap();
                    document.entities.push(entity);
                }
                let output = cook_flattened_scene(&document, &schemas).unwrap();
                (spec.scene, output.bytes)
            })
            .collect();
        let inputs: Vec<_> = cooked
            .iter()
            .map(|(id, bytes)| {
                NpakInput::new(*id, NpakEntryKind::Scene, bytes, NpakCompression::None)
            })
            .collect();
        RuntimeAssetSource::from_npak_archive(Arc::new(
            NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap(),
        ))
    }

    fn build_app(specs: &[ChunkSpec], ledger: PartitionChunkLedger) -> (App, nara_ecs::Entity) {
        let mut app = App::new();
        app.add_plugins((
            ComponentRegistryPlugin,
            AssetPlugin,
            ScenePlugin,
            SpatialPlugin,
            WorldPartitionPlugin,
        ))
        .unwrap();
        app.set_asset_source(build_source(specs)).unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(ledger);
        world.insert_resource(WorldPartitionGrid {
            cell_size: 16.0,
            load_radius: 1.0,
            unload_radius: 2.0,
            max_concurrent_preloads: 4,
            max_activations_per_frame: 4,
            cells: specs
                .iter()
                .map(|spec| WorldPartitionCell {
                    hlod_scene: None,
                    coord: spec.coord.to_grid_coord(),
                    scene: spec.scene,
                    bounds: None,
                    priority: 0,
                })
                .collect(),
        });
        let player = world
            .spawn((
                StreamingSource3d::default(),
                Transform::from_xyz(-24.0, -8.0, 0.0),
            ))
            .id();
        (app, player)
    }

    fn chunk_ready(app: &App, scene: AssetId) -> Option<SceneInstanceId> {
        let world = app.world();
        let instance = world.resource::<WorldPartitionState>().instance(scene)?;
        (world.resource::<SceneManager>().state(instance) == Some(&SceneLoadState::Ready))
            .then_some(instance)
    }

    fn until<T>(app: &mut App, mut check: impl FnMut(&App) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            if let Some(value) = check(app) {
                return value;
            }
            assert!(Instant::now() < deadline, "2D partition did not settle");
            std::thread::yield_now();
        }
    }

    fn move_player(app: &mut App, player: nara_ecs::Entity, x: f32, y: f32) {
        let mut transform = app
            .world_mut()
            .unwrap()
            .get_mut::<Transform>(player)
            .unwrap();
        transform.translation.x = x;
        transform.translation.y = y;
    }

    fn live_identity_counts(app: &mut App) -> BTreeMap<EntityUuid, usize> {
        let world = app.world_mut().unwrap();
        let mut counts = BTreeMap::new();
        for identity in world.query::<&EntityIdentity>().iter(world) {
            *counts.entry(identity.0).or_insert(0) += 1;
        }
        counts
    }

    #[test]
    fn large_2d_map_crossing_backtracking_and_save_reload_preserve_state_without_duplicates() {
        let specs = build_chunk_specs();
        let (mut app, player) = build_app(&specs, PartitionChunkLedger::new());

        // Start in negative chunk (-2, -1) and mutate/consume its entities.
        until(&mut app, |app| chunk_ready(app, specs[0].scene));
        assert_eq!(
            app.world()
                .resource::<PartitionChunkLedger>()
                .chunk_visit_count(specs[0].coord),
            1
        );
        assert_eq!(
            app.world()
                .resource::<PartitionChunkLedger>()
                .live_entity_count(specs[0].coord),
            3
        );
        {
            let world = app.world_mut().unwrap();
            let despawned =
                world.resource_scope(|world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
                    let removed = ledger.despawn_and_record(
                        world,
                        specs[0].coord,
                        specs[0].scene,
                        specs[0].chest,
                    );
                    let revision = ledger.record_mutated_in_world(
                        world,
                        specs[0].coord,
                        specs[0].scene,
                        specs[0].lever,
                        "state",
                        "pulled",
                    );
                    assert_eq!(revision, 1);
                    removed
                });
            assert!(despawned);
        }

        // Traverse 3 consecutive chunk boundaries: (-2, -1) -> (-1, -1) -> (0, -1) -> (1, -1).
        let waypoints = [(-8.0_f32, 1), (8.0_f32, 2), (24.0_f32, 3)];
        for (x, idx) in waypoints {
            move_player(&mut app, player, x, -8.0);
            until(&mut app, |app| chunk_ready(app, specs[idx].scene));
            let counts = live_identity_counts(&mut app);
            assert!(
                counts.values().all(|&count| count == 1),
                "duplicate entity spawn detected while crossing into {:?}",
                specs[idx].coord
            );
        }

        // Verify (-2, -1) and (-1, -1) unloaded while standing in (1, -1).
        until(&mut app, |app| {
            (chunk_ready(app, specs[0].scene).is_none()
                && chunk_ready(app, specs[1].scene).is_none())
            .then_some(())
        });

        // Mutate & consume entities in positive chunk (1, -1) as well.
        {
            let world = app.world_mut().unwrap();
            world.resource_scope(|world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
                assert!(ledger.despawn_and_record(
                    world,
                    specs[3].coord,
                    specs[3].scene,
                    specs[3].chest,
                ));
                ledger.record_mutated_in_world(
                    world,
                    specs[3].coord,
                    specs[3].scene,
                    specs[3].lever,
                    "beacon",
                    "online",
                );
            });
        }

        // Backtrack across all 3 boundaries to (-2, -1), oscillating on the -16.0 seam.
        for x in [8.0_f32, -8.0, -16.0, -15.5, -16.5, -24.0] {
            move_player(&mut app, player, x, -8.0);
            for _ in 0..3 {
                app.update_with_delta(Duration::ZERO).unwrap();
            }
            let counts = live_identity_counts(&mut app);
            assert!(
                counts.values().all(|&count| count == 1),
                "duplicate entity spawn detected during backtrack at x={x}"
            );
        }
        until(&mut app, |app| chunk_ready(app, specs[0].scene));

        // After backtracking to (-2, -1), consumed chest stays gone and lever stays restored.
        let counts = live_identity_counts(&mut app);
        assert_eq!(counts.get(&specs[0].chest).copied().unwrap_or(0), 0);
        assert_eq!(counts.get(&specs[0].lever).copied(), Some(1));
        assert_eq!(counts.get(&specs[0].landmark).copied(), Some(1));

        let lever_entity = app
            .world()
            .resource::<PartitionChunkLedger>()
            .live_entity(specs[0].coord, specs[0].lever)
            .unwrap();
        let persisted = app
            .world()
            .get::<ChunkEntityPersistedState>(lever_entity)
            .unwrap();
        assert_eq!(persisted.chunk, specs[0].coord);
        assert_eq!(persisted.revision, 1);
        assert_eq!(
            persisted.state.get("state").map(String::as_str),
            Some("pulled")
        );
        assert_eq!(
            app.world()
                .resource::<PartitionChunkLedger>()
                .chunk_visit_count(specs[0].coord),
            2
        );
        assert!(
            app.world()
                .resource::<PartitionChunkLedger>()
                .despawned_entities_suppressed()
                >= 1
        );

        // Save snapshot -> binary round-trip -> boot fresh App -> verify cross-chunk persistence.
        let snapshot = app.world().resource::<PartitionChunkLedger>().snapshot();
        let bytes = snapshot.try_encode_bytes().unwrap();
        let decoded = PartitionLedgerSnapshot::decode_bytes(&bytes).unwrap();
        assert_eq!(decoded, snapshot);

        let (mut reloaded_app, reloaded_player) = build_app(
            &specs,
            PartitionChunkLedger::try_from_snapshot(decoded).unwrap(),
        );
        until(&mut reloaded_app, |app| chunk_ready(app, specs[0].scene));
        let reloaded_counts = live_identity_counts(&mut reloaded_app);
        assert_eq!(
            reloaded_counts.get(&specs[0].chest).copied().unwrap_or(0),
            0
        );
        assert_eq!(reloaded_counts.get(&specs[0].lever).copied(), Some(1));
        assert_eq!(reloaded_counts.get(&specs[0].landmark).copied(), Some(1));
        let reloaded_lever = reloaded_app
            .world()
            .resource::<PartitionChunkLedger>()
            .live_entity(specs[0].coord, specs[0].lever)
            .unwrap();
        assert_eq!(
            reloaded_app
                .world()
                .get::<ChunkEntityPersistedState>(reloaded_lever)
                .and_then(|s| s.state.get("state"))
                .map(String::as_str),
            Some("pulled")
        );

        // Travel to positive chunk (1, -1) in the reloaded app and confirm its state persisted too.
        move_player(&mut reloaded_app, reloaded_player, 24.0, -8.0);
        until(&mut reloaded_app, |app| chunk_ready(app, specs[3].scene));
        let pos_counts = live_identity_counts(&mut reloaded_app);
        assert_eq!(pos_counts.get(&specs[3].chest).copied().unwrap_or(0), 0);
        assert_eq!(pos_counts.get(&specs[3].lever).copied(), Some(1));
        let reloaded_beacon = reloaded_app
            .world()
            .resource::<PartitionChunkLedger>()
            .live_entity(specs[3].coord, specs[3].lever)
            .unwrap();
        assert_eq!(
            reloaded_app
                .world()
                .get::<ChunkEntityPersistedState>(reloaded_beacon)
                .and_then(|s| s.state.get("beacon"))
                .map(String::as_str),
            Some("online")
        );
    }

    #[test]
    fn reconcile_chunk_prevents_duplicate_live_entities_in_batch() {
        let mut world = nara_ecs::World::new();
        let mut ledger = PartitionChunkLedger::new();
        let coord = ChunkCoord2d::new(-1, -1);
        let scene = asset_id(9);
        let duplicate_uuid = entity_uuid(9, 1);

        let first = world.spawn(EntityIdentity(duplicate_uuid)).id();
        let second = world.spawn(EntityIdentity(duplicate_uuid)).id();
        let instance = SceneInstanceId::from_raw(1);

        let report = ledger.reconcile_chunk(
            &mut world,
            coord,
            scene,
            instance,
            &[(duplicate_uuid, first), (duplicate_uuid, second)],
        );
        assert_eq!(report.spawned_fresh, 1);
        assert_eq!(report.duplicates_prevented, 1);
        assert_eq!(ledger.duplicate_spawns_prevented(), 1);
        assert!(world.get_entity(first).is_ok());
        assert!(world.get_entity(second).is_err());

        // Reconciling the exact same live instance again is an idempotent no-op.
        let repeat = ledger.reconcile_chunk(
            &mut world,
            coord,
            scene,
            instance,
            &[(duplicate_uuid, first)],
        );
        assert!(repeat.already_reconciled);
        assert_eq!(ledger.chunk_visit_count(coord), 1);
    }
}

use super::*;

fn asset_id(n: u8) -> AssetId {
    format!("0193f200-2222-7000-8000-0000000000{n:02x}")
        .parse()
        .unwrap()
}

fn entity_id(n: u8) -> EntityUuid {
    format!("0193f200-3333-7000-8000-0000000000{n:02x}")
        .parse()
        .unwrap()
}

fn push_str(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn push_region(out: &mut Vec<u8>, region: RegionId) {
    out.extend_from_slice(&region.x.to_le_bytes());
    out.extend_from_slice(&region.y.to_le_bytes());
    out.extend_from_slice(&region.z.to_le_bytes());
    out.extend_from_slice(region.scene.as_uuid().as_bytes());
}

#[test]
fn reconciliation_refuses_capacity_before_mutating_either_side() {
    let mut ledger = PartitionChunkLedger::new();
    let mut world = World::new();
    let chunk = ChunkCoord2d::new(3, -1);
    let instance = SceneInstanceId::from_raw(5);
    let entities = [world.spawn_empty().id(), world.spawn_empty().id()];
    let rows = entities.map(|entity| (entity_id(1), entity));
    ledger.usage.bytes = MAX_LEDGER_PAYLOAD_BYTES;
    let before = ledger.snapshot();
    let report = ledger.reconcile_chunk(&mut world, chunk, asset_id(1), instance, &rows);
    assert_eq!(
        report.refusal,
        Some(PartitionLedgerError::LimitExceeded("payload bytes"))
    );
    assert_eq!(report.activation.region, chunk.to_region_id(asset_id(1)));
    assert_eq!(ledger.snapshot(), before);
    assert_eq!(ledger.revision(), 0);
    assert_eq!(ledger.usage.bytes, MAX_LEDGER_PAYLOAD_BYTES);
    assert!(ledger.active_placements.is_empty());
    assert!(
        entities
            .iter()
            .all(|&entity| world.get_entity(entity).is_ok())
    );
}

#[test]
fn reconciliation_ignores_stale_retirement_and_remembers_the_generation() {
    let mut ledger = PartitionChunkLedger::new();
    let mut world = World::new();
    let region = RegionId::new(asset_id(2), [4, -2, 6]);
    let placement = PersistentPlacementId::new(region, entity_id(1));
    ledger
        .try_record_placement_mutated(placement, "door", "open")
        .unwrap();
    let instance = SceneInstanceId::from_raw(7);
    let key = SceneActivationKey::new(region, instance, 12);
    let entity = world.spawn_empty().id();
    let report = ledger.reconcile_activation(&mut world, key, &[(placement.entity, entity)]);
    assert_eq!(report.restored_mutated, 1);
    assert_eq!(
        world
            .get::<ChunkEntityPersistedState>(entity)
            .unwrap()
            .region,
        region
    );
    let revision = ledger.revision();
    ledger.on_region_retiring(&world, region, instance, key.generation - 1);
    assert_eq!(ledger.revision(), revision);
    assert_eq!(ledger.active_instance(region), Some(instance));
    assert_eq!(ledger.live_entity(region, placement.entity), Some(entity));
    assert_eq!(
        ledger.active_placement(placement).unwrap().generation,
        key.generation
    );
    ledger.on_region_retiring(&world, region, instance, key.generation);
    assert!(ledger.prepare_region_publish(key).is_err());
    let stale = ledger.reconcile_activation(&mut world, key, &[(placement.entity, entity)]);
    assert_eq!(stale.refusal, Some(PartitionLedgerError::InvalidActivation));
    assert!(ledger.active_instance(region).is_none());
    assert!(
        ledger
            .prepare_region_publish(SceneActivationKey {
                generation: 13,
                ..key
            })
            .is_ok()
    );
}

#[test]
fn decode_rejects_duplicate_state_keys_entities_and_chunks() {
    let scene_a = asset_id(1);
    let scene_b = asset_id(2);
    let entity_a = entity_id(1);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);

    // 1. Duplicate state key inside a mutated entity.
    let mut dup_key = Vec::new();
    dup_key.extend_from_slice(LEDGER_MAGIC);
    dup_key.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
    dup_key.extend_from_slice(&1u32.to_le_bytes());
    push_region(&mut dup_key, region_a);
    dup_key.extend_from_slice(&1u64.to_le_bytes());
    dup_key.extend_from_slice(&1u32.to_le_bytes());
    dup_key.extend_from_slice(entity_a.as_uuid().as_bytes());
    dup_key.push(1);
    dup_key.extend_from_slice(&1u64.to_le_bytes());
    dup_key.extend_from_slice(&2u32.to_le_bytes());
    push_str(&mut dup_key, "door");
    push_str(&mut dup_key, "open");
    push_str(&mut dup_key, "door");
    push_str(&mut dup_key, "closed");
    dup_key.extend_from_slice(&0u32.to_le_bytes()); // inbound
    dup_key.extend_from_slice(&0u32.to_le_bytes()); // persistent_world
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&dup_key),
        Err(PartitionLedgerError::DuplicateEntry("entity state key"))
    );

    // 2. Duplicate entity UUID inside a single region.
    let mut dup_entity = Vec::new();
    dup_entity.extend_from_slice(LEDGER_MAGIC);
    dup_entity.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
    dup_entity.extend_from_slice(&1u32.to_le_bytes());
    push_region(&mut dup_entity, region_a);
    dup_entity.extend_from_slice(&1u64.to_le_bytes());
    dup_entity.extend_from_slice(&2u32.to_le_bytes());
    dup_entity.extend_from_slice(entity_a.as_uuid().as_bytes());
    dup_entity.push(0);
    dup_entity.extend_from_slice(entity_a.as_uuid().as_bytes());
    dup_entity.push(0);
    dup_entity.extend_from_slice(&0u32.to_le_bytes());
    dup_entity.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&dup_entity),
        Err(PartitionLedgerError::DuplicateEntry("chunk entity"))
    );

    // 3. Duplicate RegionId rejected, while distinct 3D coords or scenes pass.
    let mut dup_chunk = Vec::new();
    dup_chunk.extend_from_slice(LEDGER_MAGIC);
    dup_chunk.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
    dup_chunk.extend_from_slice(&2u32.to_le_bytes());
    for _ in 0..2 {
        push_region(&mut dup_chunk, RegionId::new(scene_a, [-1, 2, -3]));
        dup_chunk.extend_from_slice(&1u64.to_le_bytes());
        dup_chunk.extend_from_slice(&0u32.to_le_bytes());
        dup_chunk.extend_from_slice(&0u32.to_le_bytes());
    }
    dup_chunk.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&dup_chunk),
        Err(PartitionLedgerError::DuplicateEntry("chunk record"))
    );

    let distinct_3d = PartitionLedgerSnapshot {
        version: PartitionLedgerSnapshot::CURRENT_VERSION,
        regions: vec![
            ChunkStateSnapshot {
                region: RegionId::new(scene_a, [-1, 2, -3]),
                visit_count: 1,
                entities: Vec::new(),
                inbound: Vec::new(),
            },
            ChunkStateSnapshot {
                region: RegionId::new(scene_a, [-1, 2, 4]),
                visit_count: 2,
                entities: Vec::new(),
                inbound: Vec::new(),
            },
            ChunkStateSnapshot {
                region: RegionId::new(scene_b, [-1, 2, -3]),
                visit_count: 3,
                entities: Vec::new(),
                inbound: Vec::new(),
            },
        ],
        persistent_world: Vec::new(),
    };
    let encoded = distinct_3d.try_encode_bytes().unwrap();
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&encoded).unwrap(),
        distinct_3d
    );
}

#[test]
fn codec_enforces_count_and_string_limits() {
    let scene = asset_id(1);
    let entity = entity_id(1);
    let region = RegionId::new(scene, [0, 0, 0]);

    let mut huge_chunks = Vec::new();
    huge_chunks.extend_from_slice(LEDGER_MAGIC);
    huge_chunks.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
    huge_chunks.extend_from_slice(&((MAX_LEDGER_CHUNKS as u32) + 1).to_le_bytes());
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&huge_chunks),
        Err(PartitionLedgerError::LimitExceeded("chunk count"))
    );

    let mut huge_entities = Vec::new();
    huge_entities.extend_from_slice(LEDGER_MAGIC);
    huge_entities.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
    huge_entities.extend_from_slice(&1u32.to_le_bytes());
    push_region(&mut huge_entities, region);
    huge_entities.extend_from_slice(&1u64.to_le_bytes());
    huge_entities.extend_from_slice(&((MAX_ENTITIES_PER_CHUNK as u32) + 1).to_le_bytes());
    huge_entities.extend_from_slice(&0u32.to_le_bytes());
    huge_entities.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&huge_entities),
        Err(PartitionLedgerError::LimitExceeded("entities per chunk"))
    );

    let mut huge_pairs = Vec::new();
    huge_pairs.extend_from_slice(LEDGER_MAGIC);
    huge_pairs.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
    huge_pairs.extend_from_slice(&1u32.to_le_bytes());
    push_region(&mut huge_pairs, region);
    huge_pairs.extend_from_slice(&1u64.to_le_bytes());
    huge_pairs.extend_from_slice(&1u32.to_le_bytes());
    huge_pairs.extend_from_slice(entity.as_uuid().as_bytes());
    huge_pairs.push(1);
    huge_pairs.extend_from_slice(&1u64.to_le_bytes());
    huge_pairs.extend_from_slice(&((MAX_STATE_PAIRS_PER_ENTITY as u32) + 1).to_le_bytes());
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&huge_pairs),
        Err(PartitionLedgerError::LimitExceeded(
            "state pairs per entity"
        ))
    );

    let mut huge_str = Vec::new();
    huge_str.extend_from_slice(LEDGER_MAGIC);
    huge_str.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
    huge_str.extend_from_slice(&1u32.to_le_bytes());
    push_region(&mut huge_str, region);
    huge_str.extend_from_slice(&1u64.to_le_bytes());
    huge_str.extend_from_slice(&1u32.to_le_bytes());
    huge_str.extend_from_slice(entity.as_uuid().as_bytes());
    huge_str.push(1);
    huge_str.extend_from_slice(&1u64.to_le_bytes());
    huge_str.extend_from_slice(&1u32.to_le_bytes());
    huge_str.extend_from_slice(&((MAX_STRING_BYTES as u32) + 1).to_le_bytes());
    huge_str.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&huge_str),
        Err(PartitionLedgerError::LimitExceeded("string length"))
    );

    let oversized_snapshot = PartitionLedgerSnapshot {
        version: PartitionLedgerSnapshot::CURRENT_VERSION,
        regions: vec![ChunkStateSnapshot {
            region,
            visit_count: 1,
            entities: vec![ChunkEntityStateSnapshot {
                entity,
                state: ChunkEntityState::Mutated {
                    revision: 1,
                    state: [("k".to_owned(), "x".repeat(MAX_STRING_BYTES + 1))]
                        .into_iter()
                        .collect(),
                },
            }],
            inbound: Vec::new(),
        }],
        persistent_world: Vec::new(),
    };
    assert_eq!(
        oversized_snapshot.try_encode_bytes(),
        Err(PartitionLedgerError::LimitExceeded("string length"))
    );
}

#[test]
fn default_snapshot_roundtrips_and_invalid_version_fails_encode_before_writing() {
    let default_snapshot = PartitionLedgerSnapshot::default();
    assert_eq!(
        default_snapshot.version,
        PartitionLedgerSnapshot::CURRENT_VERSION
    );
    let encoded = default_snapshot.try_encode_bytes().unwrap();
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&encoded)
            .unwrap()
            .try_encode_bytes()
            .unwrap(),
        encoded
    );
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&encoded).unwrap(),
        default_snapshot
    );

    for bad_version in [0_u32, 2, 99, u32::MAX] {
        let invalid = PartitionLedgerSnapshot {
            version: bad_version,
            regions: Vec::new(),
            persistent_world: Vec::new(),
        };
        assert_eq!(
            invalid.try_encode_bytes(),
            Err(PartitionLedgerError::UnsupportedVersion(bad_version))
        );
        assert_eq!(
            invalid.validate(),
            Err(PartitionLedgerError::UnsupportedVersion(bad_version))
        );
    }
}

#[test]
fn encode_rejects_payload_budget_overflow_before_allocating_output_buffer() {
    let scene = asset_id(1);
    let entity = entity_id(1);
    let value = "v".repeat(MAX_STRING_BYTES);
    let state: BTreeMap<String, String> = (0..1_050)
        .map(|i| (format!("k{i:04}"), value.clone()))
        .collect();
    let oversized_entity = PartitionLedgerSnapshot {
        version: PartitionLedgerSnapshot::CURRENT_VERSION,
        regions: vec![ChunkStateSnapshot {
            region: RegionId::new(scene, [0, 0, 0]),
            visit_count: 1,
            entities: vec![ChunkEntityStateSnapshot {
                entity,
                state: ChunkEntityState::Mutated { revision: 1, state },
            }],
            inbound: Vec::new(),
        }],
        persistent_world: Vec::new(),
    };
    assert_eq!(
        oversized_entity.validate_and_measure(),
        Err(PartitionLedgerError::LimitExceeded("payload bytes"))
    );
    assert_eq!(
        oversized_entity.try_encode_bytes(),
        Err(PartitionLedgerError::LimitExceeded("payload bytes"))
    );
}

#[test]
fn record_mutated_rejects_oversized_value_before_writing() {
    let chunk = ChunkCoord2d::new(0, 0);
    let scene = asset_id(1);
    let entity = entity_id(1);

    let mut ledger = PartitionChunkLedger::new();
    assert_eq!(
        ledger.record_mutated(
            chunk,
            scene,
            entity,
            "note",
            "x".repeat(MAX_STRING_BYTES + 1)
        ),
        0
    );
    assert_eq!(ledger.snapshot(), PartitionLedgerSnapshot::default());

    let mut guarded = PartitionChunkLedger::new();
    assert_eq!(
        guarded.try_record_mutated(chunk, scene, entity, "k", "x".repeat(MAX_STRING_BYTES + 1),),
        Err(PartitionLedgerError::LimitExceeded("string length"))
    );
    assert!(guarded.entity_state((chunk, scene), entity).is_none());

    for i in 0..MAX_STATE_PAIRS_PER_ENTITY {
        assert_eq!(
            guarded
                .try_record_mutated(chunk, scene, entity, format!("k{i:04}"), "ok")
                .unwrap(),
            (i + 1) as u64
        );
    }
    assert_eq!(
        guarded.try_record_mutated(chunk, scene, entity, "overflow_key", "no"),
        Err(PartitionLedgerError::LimitExceeded(
            "state pairs per entity"
        ))
    );
    assert_eq!(
        guarded
            .try_record_mutated(chunk, scene, entity, "k0000", "updated")
            .unwrap(),
        (MAX_STATE_PAIRS_PER_ENTITY + 1) as u64
    );
    let bytes = guarded.snapshot().try_encode_bytes().unwrap();
    let decoded = PartitionLedgerSnapshot::decode_bytes(&bytes).unwrap();
    assert_eq!(decoded, guarded.snapshot());
}

#[test]
fn schema_postcard_roundtrip_preserves_3d_regions_migrations_and_persistent_world() {
    use nara_reflect::Schema;

    let region_a = RegionId::new(asset_id(1), [0, 0, -2]);
    let region_b = RegionId::new(asset_id(2), [1, -1, 3]);
    let chest = entity_id(1);
    let door = entity_id(2);
    let npc = entity_id(3);
    let companion = entity_id(4);

    let mut ledger = PartitionChunkLedger::new();
    ledger.record_region_despawned(region_a, chest);
    ledger.record_region_mutated(region_a, door, "open", "true");
    ledger.record_region_mutated(region_a, npc, "dialog", "greeted");
    let npc_placement = PersistentPlacementId::new(region_a, npc);
    let plan = ledger
        .plan_migration(
            OwnershipTarget::Region(region_b),
            MigratedInboundRecord {
                placement: npc_placement,
                template_scene: region_a.scene,
                template_entity: npc,
                absolute_translation: WorldPoint3d::from_array([128.5, 4.0, -32.25]),
                rotation: Quat::from_rotation_y(0.5),
                scale: Vec3::new(1.0, 1.25, 1.0),
                persisted_state: None,
            },
        )
        .unwrap();
    ledger.record_migration(
        plan,
        Entity::from_bits(10),
        Some((SceneInstanceId::from_raw(2), 1)),
        &[],
    );
    let comp_placement = PersistentPlacementId::new(region_a, companion);
    let plan = ledger
        .plan_migration(
            OwnershipTarget::PersistentWorld,
            MigratedInboundRecord {
                placement: comp_placement,
                template_scene: region_a.scene,
                template_entity: companion,
                absolute_translation: WorldPoint3d::from_array([5000.0, 12.0, -9000.0]),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
                persisted_state: None,
            },
        )
        .unwrap();
    ledger.record_migration(plan, Entity::from_bits(11), None, &[]);

    let snapshot = ledger.snapshot();
    let postcard_bytes = snapshot.encode_postcard().unwrap();
    let decoded = PartitionLedgerSnapshot::decode_postcard(&postcard_bytes).unwrap();
    assert_eq!(decoded, snapshot);

    let binary_bytes = snapshot.try_encode_bytes().unwrap();
    let decoded_bin = PartitionLedgerSnapshot::decode_bytes(&binary_bytes).unwrap();
    assert_eq!(decoded_bin, snapshot);
}

#[test]
fn snapshot_bijection_and_unit_quaternion_validation() {
    use nara_reflect::Schema;

    let region_a = RegionId::new(asset_id(1), [0, 0, 0]);
    let region_b = RegionId::new(asset_id(2), [1, 0, 0]);
    let region_c = RegionId::new(asset_id(3), [2, 0, 0]);
    let npc = entity_id(7);
    let placement = PersistentPlacementId::new(region_a, npc);

    let valid_record = MigratedInboundRecord {
        placement,
        template_scene: region_a.scene,
        template_entity: npc,
        absolute_translation: WorldPoint3d::new(10.0, 2.0, -3.0),
        rotation: Quat::from_rotation_y(0.75),
        scale: Vec3::ONE,
        persisted_state: None,
    };

    // 1. Dangling Migrated pointer with no inbound record must be rejected everywhere.
    let dangling = PartitionLedgerSnapshot {
        version: PartitionLedgerSnapshot::CURRENT_VERSION,
        regions: vec![ChunkStateSnapshot {
            region: region_a,
            visit_count: 1,
            entities: vec![ChunkEntityStateSnapshot {
                entity: npc,
                state: ChunkEntityState::Migrated {
                    destination: OwnershipTarget::Region(region_b),
                },
            }],
            inbound: Vec::new(),
        }],
        persistent_world: Vec::new(),
    };
    assert_eq!(
        dangling.validate(),
        Err(PartitionLedgerError::InconsistentMigrationState)
    );
    assert_eq!(
        dangling.try_encode_bytes(),
        Err(PartitionLedgerError::InconsistentMigrationState)
    );
    assert!(
        dangling.encode_postcard().is_err(),
        "Schema::encode_postcard must also reject inconsistent migration snapshots"
    );

    // Craft matching wire bytes for dangling pointer and verify decode_bytes rejects it.
    let mut dangling_wire = Vec::new();
    dangling_wire.extend_from_slice(LEDGER_MAGIC);
    dangling_wire.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
    dangling_wire.extend_from_slice(&1u32.to_le_bytes());
    push_region(&mut dangling_wire, region_a);
    dangling_wire.extend_from_slice(&1u64.to_le_bytes());
    dangling_wire.extend_from_slice(&1u32.to_le_bytes());
    dangling_wire.extend_from_slice(npc.as_uuid().as_bytes());
    dangling_wire.push(2); // Migrated
    dangling_wire.push(0); // Region
    push_region(&mut dangling_wire, region_b);
    dangling_wire.extend_from_slice(&0u32.to_le_bytes()); // inbound
    dangling_wire.extend_from_slice(&0u32.to_le_bytes()); // persistent_world
    assert_eq!(
        PartitionLedgerSnapshot::decode_bytes(&dangling_wire),
        Err(PartitionLedgerError::InconsistentMigrationState)
    );

    // 2. Orphan inbound record without a matching Migrated pointer must be rejected.
    let orphan_inbound = PartitionLedgerSnapshot {
        version: PartitionLedgerSnapshot::CURRENT_VERSION,
        regions: vec![ChunkStateSnapshot {
            region: region_b,
            visit_count: 1,
            entities: Vec::new(),
            inbound: vec![valid_record.clone()],
        }],
        persistent_world: Vec::new(),
    };
    assert_eq!(
        orphan_inbound.validate(),
        Err(PartitionLedgerError::InconsistentMigrationState)
    );

    // 3. Mismatched destination (A points to B, but inbound lives in C) must be rejected.
    let wrong_dest = PartitionLedgerSnapshot {
        version: PartitionLedgerSnapshot::CURRENT_VERSION,
        regions: vec![
            ChunkStateSnapshot {
                region: region_a,
                visit_count: 1,
                entities: vec![ChunkEntityStateSnapshot {
                    entity: npc,
                    state: ChunkEntityState::Migrated {
                        destination: OwnershipTarget::Region(region_b),
                    },
                }],
                inbound: Vec::new(),
            },
            ChunkStateSnapshot {
                region: region_c,
                visit_count: 1,
                entities: Vec::new(),
                inbound: vec![valid_record.clone()],
            },
        ],
        persistent_world: Vec::new(),
    };
    assert_eq!(
        wrong_dest.validate(),
        Err(PartitionLedgerError::InconsistentMigrationState)
    );

    // 4. Non-unit quaternion fails has_valid_pose()/validate(), while local_transform normalizes.
    let mut non_unit = valid_record;
    non_unit.rotation = Quat::from_xyzw(0.0, 2.0, 0.0, 2.0);
    assert!(!non_unit.has_valid_pose());
    let local = non_unit.local_transform(WorldOriginOffset3d::default(), false);
    assert!(
        (local.rotation.length_squared() - 1.0).abs() <= 1e-5,
        "local_transform must normalize rotation, got {:?}",
        local.rotation
    );
    let bad_pose_snapshot = PartitionLedgerSnapshot {
        version: PartitionLedgerSnapshot::CURRENT_VERSION,
        regions: vec![ChunkStateSnapshot {
            region: region_a,
            visit_count: 1,
            entities: vec![ChunkEntityStateSnapshot {
                entity: npc,
                state: ChunkEntityState::Migrated {
                    destination: OwnershipTarget::PersistentWorld,
                },
            }],
            inbound: Vec::new(),
        }],
        persistent_world: vec![non_unit],
    };
    assert_eq!(
        bad_pose_snapshot.validate(),
        Err(PartitionLedgerError::InvalidPose)
    );
}

#[test]
fn try_record_region_mutated_enforces_state_pair_limit_on_migrated_entities() {
    let region_a = RegionId::new(asset_id(1), [0, 0, 0]);
    let region_b = RegionId::new(asset_id(2), [1, 0, 0]);
    let npc_region = entity_id(10);
    let npc_pw = entity_id(11);

    let mut ledger = PartitionChunkLedger::new();
    let placement_b = PersistentPlacementId::new(region_a, npc_region);
    let plan = ledger
        .plan_migration(
            OwnershipTarget::Region(region_b),
            MigratedInboundRecord {
                placement: placement_b,
                template_scene: region_a.scene,
                template_entity: npc_region,
                absolute_translation: WorldPoint3d::from_array([1.0, 2.0, 3.0]),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
                persisted_state: None,
            },
        )
        .unwrap();
    ledger.record_migration(
        plan,
        Entity::from_bits(1),
        Some((SceneInstanceId::from_raw(2), 1)),
        &[],
    );
    let placement_pw = PersistentPlacementId::new(region_a, npc_pw);
    let plan = ledger
        .plan_migration(
            OwnershipTarget::PersistentWorld,
            MigratedInboundRecord {
                placement: placement_pw,
                template_scene: region_a.scene,
                template_entity: npc_pw,
                absolute_translation: WorldPoint3d::from_array([4.0, 5.0, 6.0]),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
                persisted_state: None,
            },
        )
        .unwrap();
    ledger.record_migration(plan, Entity::from_bits(2), None, &[]);

    // Mutate migrated entity via its CURRENT region (region_b) up to MAX_STATE_PAIRS_PER_ENTITY!
    for i in 0..MAX_STATE_PAIRS_PER_ENTITY {
        assert_eq!(
            ledger
                .try_record_region_mutated(region_b, npc_region, format!("k{i:04}"), "v")
                .unwrap(),
            (i + 1) as u64
        );
    }
    assert_eq!(
        ledger.try_record_region_mutated(region_b, npc_region, "overflow", "no"),
        Err(PartitionLedgerError::LimitExceeded(
            "state pairs per entity"
        ))
    );
    // Updating an existing key still succeeds.
    assert_eq!(
        ledger
            .try_record_region_mutated(region_b, npc_region, "k0000", "updated")
            .unwrap(),
        (MAX_STATE_PAIRS_PER_ENTITY + 1) as u64
    );
    // Ensure no corrupt entry was added to region_b's persisted_entities!
    assert!(ledger.entity_state(region_b, npc_region).is_none());

    // Same limit enforced for PersistentWorld entities!
    for i in 0..MAX_STATE_PAIRS_PER_ENTITY {
        assert_eq!(
            ledger
                .try_record_region_mutated(region_a, npc_pw, format!("p{i:04}"), "v")
                .unwrap(),
            (i + 1) as u64
        );
    }
    assert_eq!(
        ledger.try_record_region_mutated(region_a, npc_pw, "overflow", "no"),
        Err(PartitionLedgerError::LimitExceeded(
            "state pairs per entity"
        ))
    );
}
#[test]
fn detach_observer_replans_ledger_usage_and_rolls_back_failed_admission() {
    use crate::{MigrationTarget, SceneError, ScenePlugin, spatial::RenderOrder2d};
    use nara_ecs::{ChildOf, On, ResMut, bevy_ecs::lifecycle::Remove};
    let region = RegionId::new(asset_id(8), [0; 3]);
    let p = PersistentPlacementId::new(region, entity_id(1));
    for full in [false, true] {
        let mut app = nara_app::App::new();
        app.add_plugins((
            nara_reflect::ComponentRegistryPlugin,
            nara_asset::AssetPlugin,
            ScenePlugin,
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        world.init_resource::<PartitionChunkLedger>();
        let parent = world
            .spawn((
                Transform::from_xy(3., 4.),
                RenderOrder2d {
                    sub_order: 2.,
                    ..Default::default()
                },
            ))
            .id();
        let local = Transform::from_xy(1., 2.);
        let child = world
            .spawn((
                ChildOf(parent),
                local,
                PersistentPlacement(p),
                crate::EntityIdentity(p.entity),
            ))
            .id();
        let sibling = world.spawn(ChildOf(parent)).id();
        world.add_observer(
            move |event: On<Remove<ChildOf>>, mut ledger: ResMut<PartitionChunkLedger>| {
                if event.entity == child {
                    ledger
                        .try_record_placement_mutated(p, "observer", "kept")
                        .unwrap();
                    ledger
                        .try_record_region_mutated(region, entity_id(2), "another", "row")
                        .unwrap();
                    if full {
                        // Exercise the exact admission boundary without allocating a 64 MiB save.
                        ledger.usage.bytes = MAX_LEDGER_PAYLOAD_BYTES;
                    }
                }
            },
        );
        let result =
            SceneManager::migrate_entity_ownership(world, child, MigrationTarget::PersistentWorld);
        let ledger = world.resource::<PartitionChunkLedger>();
        assert_eq!(
            ledger.placement_persisted_state(p).unwrap().state["observer"],
            "kept"
        );
        assert!(ledger.entity_state(region, entity_id(2)).is_some());
        if full {
            assert!(matches!(
                result,
                Err(SceneError::PartitionLedger(
                    PartitionLedgerError::LimitExceeded(_)
                ))
            ));
            assert_eq!(ledger.usage.bytes, MAX_LEDGER_PAYLOAD_BYTES);
            assert_eq!(world.get::<ChildOf>(child).unwrap().parent(), parent);
            assert_eq!(world.get::<Transform>(child), Some(&local));
            assert!(world.get::<RenderOrder2d>(child).is_none());
            assert!(
                world
                    .get::<crate::spatial::GlobalRenderOrder2d>(child)
                    .is_none()
            );
            assert_eq!(
                &world.get::<Children>(parent).unwrap()[..],
                &[child, sibling]
            );
            assert!(ledger.persistent_world_record(p).is_none());
            assert!(
                !world
                    .resource::<SceneManager>()
                    .is_persistent_world_entity(child)
            );
        } else {
            result.unwrap();
            assert!(world.get::<ChildOf>(child).is_none());
            assert_eq!(
                ledger
                    .persistent_world_record(p)
                    .unwrap()
                    .persisted_state
                    .as_ref()
                    .unwrap()
                    .state["observer"],
                "kept"
            );
            let snapshot = ledger.snapshot();
            assert_eq!(
                ledger.usage.bytes,
                snapshot.try_encode_bytes().unwrap().len()
            );
            assert_eq!(
                ledger.usage.entities,
                PartitionChunkLedger::try_from_snapshot(snapshot)
                    .unwrap()
                    .usage
                    .entities
            );
        }
    }
}

#[test]
fn admission_matches_npl1_and_rejects_unencodable_deltas() {
    let a = RegionId::new(asset_id(8), [0; 3]);
    let b = RegionId::new(asset_id(9), [1, 0, 0]);
    let p = PersistentPlacementId::new(a, entity_id(1));
    let mut ledger = PartitionChunkLedger::new();
    let verify = |ledger: &PartitionChunkLedger| {
        let snapshot = ledger.snapshot();
        assert_eq!(
            ledger.usage.bytes,
            snapshot.try_encode_bytes().unwrap().len()
        );
        let restored = PartitionChunkLedger::try_from_snapshot(snapshot).unwrap();
        assert_eq!(ledger.usage.entities, restored.usage.entities);
    };
    ledger.try_record_placement_mutated(p, "k", "data").unwrap();
    verify(&ledger);
    for owner in [
        OwnershipTarget::Region(b),
        OwnershipTarget::PersistentWorld,
        OwnershipTarget::Region(a),
    ] {
        let plan = ledger
            .plan_migration(
                owner,
                MigratedInboundRecord {
                    placement: p,
                    template_scene: a.scene,
                    template_entity: p.entity,
                    absolute_translation: [0.; 3].into(),
                    rotation: Quat::IDENTITY,
                    scale: Vec3::ONE,
                    persisted_state: None,
                },
            )
            .unwrap();
        ledger.record_migration(plan, Entity::from_bits(1), None, &[]);
        verify(&ledger);
        ledger.try_record_placement_mutated(p, "k", "z").unwrap();
        ledger.try_record_placement_mutated(p, "b", "two").unwrap();
        verify(&ledger);
    }
    ledger.try_record_placement_despawned(p).unwrap();
    verify(&ledger);
    let old = ledger.snapshot();
    ledger.usage.bytes = MAX_LEDGER_PAYLOAD_BYTES;
    assert_eq!(
        ledger.try_record_placement_mutated(p, "k", "x"),
        Err(PartitionLedgerError::LimitExceeded("payload bytes"))
    );
    assert_eq!(ledger.snapshot(), old);
    assert!(
        PartitionChunkLedger::try_from_snapshot(PartitionLedgerSnapshot { version: 2, ..old })
            .is_err()
    );
}

#[test]
fn crossing_an_axis_parallel_to_the_last_chunk_does_not_overflow() {
    let x = f64::from(i32::MAX);
    let chunks = ChunkCoord2d::crossed_chunks_along([x + 0.1, 0.5], [x + 0.9, 1.5], 1.).unwrap();
    assert_eq!(
        chunks,
        [
            ChunkCoord2d::new(i32::MAX, 0),
            ChunkCoord2d::new(i32::MAX, 1)
        ]
    );
}

#[test]
fn restored_max_revision_refuses_mutation_without_changing_the_save() {
    let region = RegionId::new(asset_id(1), [0; 3]);
    let entity = entity_id(1);
    let snapshot = PartitionLedgerSnapshot {
        regions: vec![ChunkStateSnapshot {
            region,
            visit_count: 1,
            inbound: Vec::new(),
            entities: vec![ChunkEntityStateSnapshot {
                entity,
                state: ChunkEntityState::Mutated {
                    revision: u64::MAX,
                    state: BTreeMap::new(),
                },
            }],
        }],
        ..Default::default()
    };
    let mut ledger = PartitionChunkLedger::try_from_snapshot(snapshot.clone()).unwrap();
    let before = (ledger.stamp(), ledger.usage.bytes);
    assert_eq!(
        ledger.try_record_region_mutated(region, entity, "key", "value"),
        Err(PartitionLedgerError::LimitExceeded("entity revision"))
    );
    let chunk = ChunkCoord2d::new(0, 0);
    assert_eq!(
        ledger.try_record_mutated(chunk, region.scene, entity, "key", "value"),
        Err(PartitionLedgerError::LimitExceeded("entity revision"))
    );
    assert_eq!(
        ledger.try_record_mutated_in_world(
            &mut World::new(),
            chunk,
            region.scene,
            entity,
            "key",
            "value"
        ),
        Err(PartitionLedgerError::LimitExceeded("entity revision"))
    );
    assert_eq!(
        ledger.record_region_mutated(region, entity, "key", "value"),
        0
    );
    assert_eq!(
        ledger.record_mutated(chunk, region.scene, entity, "key", "value"),
        0
    );
    assert_eq!(before, (ledger.stamp(), ledger.usage.bytes));
    assert_eq!(ledger.snapshot(), snapshot);
}

#[test]
fn crossing_between_finite_endpoints_rejects_infinite_displacement() {
    assert!(
        ChunkCoord2d::crossed_chunks_along([-f64::MAX, 0.], [f64::MAX, 0.], f64::MAX).is_none()
    );
}

#[test]
fn reconcile_suppresses_linked_descendants_and_keeps_idempotent_duplicates() {
    let mut ledger = PartitionChunkLedger::new();
    let mut world = World::new();
    let region = RegionId::new(asset_id(1), [0; 3]);
    let parent = world.spawn_empty().id();
    let relay = world.spawn(nara_ecs::ChildOf(parent)).id();
    let child = world.spawn(nara_ecs::ChildOf(relay)).id();
    let kept = world.spawn_empty().id();
    ledger.record_region_despawned(region, entity_id(1));
    let report = ledger.reconcile_activation(
        &mut world,
        SceneActivationKey::new(region, SceneInstanceId::from_raw(1), 1),
        &[
            (entity_id(2), child),
            (entity_id(1), parent),
            (entity_id(3), kept),
            (entity_id(3), kept),
        ],
    );
    assert!(report.refusal.is_none());
    assert_eq!(report.duplicates_prevented, 0);
    assert!(world.get_entity(child).is_err());
    assert!(world.get_entity(kept).is_ok());
    assert_eq!(ledger.live_entity_count(region), 1);
    assert!(
        ledger
            .active_placement(PersistentPlacementId::new(region, entity_id(2)))
            .is_none()
    );
}

#[test]
fn publish_plan_rejects_a_replaced_ledger_of_equal_revision() {
    let region = RegionId::new(asset_id(1), [0; 3]);
    let plan = PartitionChunkLedger::new()
        .prepare_region_publish(SceneActivationKey::new(
            region,
            SceneInstanceId::from_raw(1),
            1,
        ))
        .unwrap();
    let mut replacement = PartitionChunkLedger::new();
    assert_eq!(
        replacement.commit_region_publish(plan, &PlacementRestore::default(), 0, 0, 0, 0),
        Err(PartitionLedgerError::InvalidActivation)
    );
    assert_eq!(replacement.chunk_visit_count(region), 0);
}

#[test]
fn checked_pose_honors_exact_root_affine_and_rejects_unrepresentable_coordinates() {
    let mut world = World::new();
    let mut affine = Affine3A::from_translation(Vec3::X).as_daffine3();
    let entity = world
        .spawn((Transform::IDENTITY, SpatialAffineOverride(affine)))
        .id();
    assert_eq!(
        extract_local_origin_pose(&world, entity)
            .unwrap()
            .0
            .translation,
        Vec3::X
    );
    affine.matrix3.y_axis.x = 0.5;
    world
        .entity_mut(entity)
        .insert(SpatialAffineOverride(affine));
    assert_eq!(
        extract_local_origin_pose(&world, entity),
        Err(PartitionLedgerError::InvalidPose)
    );
    let record = MigratedInboundRecord {
        placement: PersistentPlacementId::new(RegionId::new(asset_id(1), [0; 3]), entity_id(1)),
        template_scene: asset_id(1),
        template_entity: entity_id(1),
        absolute_translation: [1e100, 0., 0.].into(),
        rotation: Quat::IDENTITY,
        scale: Vec3::ONE,
        persisted_state: None,
    };
    for exempt in [true, false] {
        assert_eq!(
            record.checked_local_transform(WorldOriginOffset3d::default(), exempt),
            Err(PartitionLedgerError::InvalidPose)
        );
    }
}

#[test]
fn relay_without_transform_ignores_stale_affine_override() {
    let mut world = World::new();
    let relay = world
        .spawn(SpatialAffineOverride(
            Affine3A::from_translation(Vec3::X).as_daffine3(),
        ))
        .id();
    world.entity_mut(relay).remove::<Transform>();
    let child = world
        .spawn((nara_ecs::ChildOf(relay), Transform::IDENTITY))
        .id();
    assert_eq!(
        extract_local_origin_pose(&world, child).unwrap().0,
        Transform::IDENTITY
    );
}

use super::*;
#[test]
fn member_index_tracks_backfill_transfers_and_hook_spawns() {
    #[derive(Component)]
    struct SpawnOnRemoval;
    let mut world = World::new();
    let first = SceneInstanceId::from_raw(1);
    let second = SceneInstanceId::from_raw(2);
    world
        .register_component_hooks::<SpawnOnRemoval>()
        .on_remove(|mut world, _| {
            world
                .commands()
                .spawn(SceneMember(SceneInstanceId::from_raw(1)));
        });
    let entity = world.spawn((SceneMember(first), SpawnOnRemoval)).id();
    world.init_resource::<SceneMemberIndex>();
    assert_eq!(scene_members(&world, first).next(), Some(entity));
    world.entity_mut(entity).insert(SceneMember(second));
    assert!(scene_members(&world, first).next().is_none());
    assert_eq!(scene_members(&world, second).next(), Some(entity));
    world.despawn(entity);
    world.flush();
    assert!(scene_members(&world, second).next().is_none());
    let spawned = scene_members(&world, first).next().unwrap();
    world.entity_mut(spawned).remove::<SceneMember>();
    assert!(world.resource::<SceneMemberIndex>().0.is_empty());
}

#[test]
fn incomplete_retirement_retains_still_live_uuid_candidates_until_completed() {
    #[derive(Component)]
    struct PersistentSpawnHook;

    #[derive(Resource, Default)]
    struct RemainingSpawns(usize);

    let mut world = World::new();
    world.init_resource::<SceneManager>();
    world.init_resource::<Messages<SceneEvent>>();
    world.insert_resource(RemainingSpawns(10));

    let instance = SceneInstanceId::from_raw(41);
    let scene_id: AssetId = "0193f100-2222-7000-8000-000000000140".parse().unwrap();
    let kept_uuid: EntityUuid = "0193f100-2222-7000-8000-000000000141".parse().unwrap();
    let gone_uuid: EntityUuid = "0193f100-2222-7000-8000-000000000142".parse().unwrap();
    let stubborn_uuid: EntityUuid = "0193f100-2222-7000-8000-000000000143".parse().unwrap();

    world
        .register_component_hooks::<PersistentSpawnHook>()
        .on_remove(|mut world, _| {
            let remaining = &mut world.resource_mut::<RemainingSpawns>().0;
            if *remaining > 0 {
                *remaining -= 1;
                world.commands().spawn((
                    SceneMember(SceneInstanceId::from_raw(41)),
                    PersistentSpawnHook,
                ));
            }
        });

    let kept = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: kept_uuid,
            }),
            PersistentSpawnHook,
        ))
        .id();
    let gone = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: gone_uuid,
            }),
        ))
        .id();
    let mut entry = Instance::loading(scene_id);
    entry.state = SceneLoadState::Ready;
    entry.entities.insert(kept_uuid, kept);
    entry.entities.insert(gone_uuid, gone);
    let mut manager = world.resource_mut::<SceneManager>();
    manager.instances.insert(instance, entry);
    manager
        .uuid_candidates
        .entry(kept_uuid)
        .or_default()
        .insert(kept, instance);
    manager
        .uuid_candidates
        .entry(gone_uuid)
        .or_default()
        .insert(gone, instance);

    let other = SceneInstanceId::from_raw(42);
    let mut other_entry = Instance::loading(scene_id);
    other_entry.state = SceneLoadState::Ready;
    world
        .resource_mut::<SceneManager>()
        .instances
        .insert(other, other_entry);

    unload(&mut world, instance);
    assert!(
        world
            .resource::<SceneManager>()
            .unfinished_retirements
            .contains_key(&instance)
    );
    assert!(
        !world
            .resource::<SceneManager>()
            .uuid_candidates
            .contains_key(&gone_uuid)
    );

    // Transferred or still-live candidates owned by a sibling instance must never be evicted
    // when this instance completes its unfinished retirement.
    let stubborn = world
        .spawn((
            SceneMember(other),
            SceneEntityIdentity(LiveEntityAddress {
                instance: other,
                entity: stubborn_uuid,
            }),
        ))
        .id();
    world
        .resource_mut::<SceneManager>()
        .uuid_candidates
        .entry(stubborn_uuid)
        .or_default()
        .insert(stubborn, other);
    world
        .resource_mut::<SceneManager>()
        .unfinished_retirements
        .get_mut(&instance)
        .unwrap()
        .entry
        .entities
        .insert(stubborn_uuid, stubborn);

    // Add a still-live entity for `instance` and verify an incomplete retry preserves its candidate.
    world.resource_mut::<RemainingSpawns>().0 = 24;
    let live_member = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: kept_uuid,
            }),
            PersistentSpawnHook,
        ))
        .id();
    world
        .resource_mut::<SceneManager>()
        .uuid_candidates
        .entry(kept_uuid)
        .or_default()
        .insert(live_member, instance);
    // Keep a second live entity under `kept_uuid` that survives the first pass by holding another
    // entity reference in `unfinished_retirements` while `other` owns `stubborn`.
    let job = world
        .resource_mut::<SceneManager>()
        .unfinished_retirements
        .remove(&instance)
        .unwrap();
    retire(&mut world, instance, Some(job));
    assert!(
        world
            .resource::<SceneManager>()
            .unfinished_retirements
            .contains_key(&instance)
    );
    assert!(
        world
            .resource::<SceneManager>()
            .uuid_in_use(&world, stubborn_uuid, None)
    );

    // Now allow cleanup to finish and verify retirement completes while keeping `other`'s UUID live.
    world.resource_mut::<RemainingSpawns>().0 = 0;
    let job = world
        .resource_mut::<SceneManager>()
        .unfinished_retirements
        .remove(&instance)
        .unwrap();
    retire(&mut world, instance, Some(job));
    assert!(
        !world
            .resource::<SceneManager>()
            .unfinished_retirements
            .contains_key(&instance)
    );
    assert!(
        world
            .resource::<SceneManager>()
            .uuid_in_use(&world, stubborn_uuid, None)
    );
}

#[cfg(feature = "serde")]
#[test]
fn rollback_staging_retires_live_bridge_field_versions() {
    use crate::runtime::bridge::{
        RuntimeBridgeLimits, RuntimeBridgeSession, RuntimeOp,
        live::{
            FencedWrite, LiveBridgeRequest, LiveBridgeResponse, LiveReceiptLimits, LiveSampleStamp,
            LiveWriteAtomicity, OperationKey, ReliableWriteBatch, ReliableWritePayload,
            SamplePhase, execute_live_bridge,
        },
    };
    use crate::{ScenePlugin, spatial::Transform};
    use nara_app::App;
    use nara_asset::AssetPlugin;
    use nara_reflect::{
        ComponentFieldPath, ComponentRegistryPlugin, ComponentTypeId, ComponentValue,
        RegisterRuntimeAccess, RuntimeComponentPermissions, Schema,
    };

    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    app.register_runtime_access::<Transform>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let world = app.world_mut().unwrap();

    let instance = SceneInstanceId::from_raw(77);
    let scene_id: AssetId = "0193f100-2222-7000-8000-000000000176".parse().unwrap();
    let uuid: EntityUuid = "0193f100-2222-7000-8000-000000000177".parse().unwrap();
    let entity = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: uuid,
            }),
            Transform::IDENTITY,
        ))
        .id();
    let mut entry = Instance::loading(scene_id);
    entry.state = SceneLoadState::Ready;
    entry.entities.insert(uuid, entity);
    let world_id = world.id();
    let mut manager = world.resource_mut::<SceneManager>();
    manager.world = Some(world_id);
    manager.instances.insert(instance, entry);

    RuntimeBridgeSession::open_live(
        world,
        1,
        RuntimeBridgeLimits::default(),
        LiveReceiptLimits::default(),
    )
    .unwrap();
    let payload = ReliableWritePayload {
        fence: Default::default(),
        expected_revision: None,
        atomicity: LiveWriteAtomicity::Batch,
        operations: vec![FencedWrite {
            operation: RuntimeOp::WriteField {
                target: LiveEntityAddress {
                    instance,
                    entity: uuid,
                },
                component: ComponentTypeId::new(Transform::COMPONENT_ID),
                path: "translation.x".parse::<ComponentFieldPath>().unwrap(),
                value: ComponentValue::f64(3.0).unwrap(),
            },
            expected_value: None,
            expected_field_version: None,
        }],
    };
    let key = OperationKey {
        session_epoch: 1,
        caller_id: 1,
        op_id: 1,
        request_digest: payload.digest().unwrap(),
    };
    let stamp = LiveSampleStamp {
        session_epoch: 1,
        control_gen: 0,
        fixed_tick: 1,
        sample_phase: SamplePhase::PostFixed,
    };
    let write_resp = execute_live_bridge(
        world,
        stamp,
        LiveBridgeRequest::ReliableWrite(ReliableWriteBatch { key, payload }),
    );
    assert!(
        matches!(
            write_resp,
            LiveBridgeResponse::Receipt(receipt) if receipt.committed_prefix == 1
        ),
        "unexpected write response: {write_resp:?}"
    );
    let before = execute_live_bridge(
        world,
        stamp,
        LiveBridgeRequest::ReadField {
            session_epoch: 1,
            target: LiveEntityAddress {
                instance,
                entity: uuid,
            },
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: "translation.x".parse().unwrap(),
        },
    );
    assert!(
        matches!(
            before,
            LiveBridgeResponse::Field {
                field_version: 1,
                ..
            }
        ),
        "unexpected pre-rollback read: {before:?}"
    );

    rollback_staging(world, instance, false);

    // Recreate an entity at the same address; its field version must have been cleared by rollback_staging.
    let revived = world
        .spawn((
            SceneMember(instance),
            SceneEntityIdentity(LiveEntityAddress {
                instance,
                entity: uuid,
            }),
            Transform::IDENTITY,
        ))
        .id();
    let mut entry = Instance::loading(scene_id);
    entry.state = SceneLoadState::Ready;
    entry.entities.insert(uuid, revived);
    world
        .resource_mut::<SceneManager>()
        .instances
        .insert(instance, entry);
    let after = execute_live_bridge(
        world,
        stamp,
        LiveBridgeRequest::ReadField {
            session_epoch: 1,
            target: LiveEntityAddress {
                instance,
                entity: uuid,
            },
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: "translation.x".parse().unwrap(),
        },
    );
    assert!(
        matches!(
            after,
            LiveBridgeResponse::Field {
                field_version: 0,
                ..
            }
        ),
        "expected cleared field version after rollback_staging, got: {after:?}"
    );
}

#[test]
fn exhausted_ids_cannot_replace_live_regions_or_enqueue_zero() {
    let scene = AssetId::try_from_bytes([1; 16]).unwrap();
    let region = RegionId::new(scene, [0; 3]);
    let mut manager = SceneManager {
        next: u64::MAX - 1,
        ..Default::default()
    };
    let last = manager.load_region_scene(region);
    assert_eq!(manager.generation(last), Some(u64::MAX));
    let failed = manager.load_region_scene(RegionId::new(scene, [1; 3]));
    assert!(manager.state(failed).is_some_and(SceneLoadState::is_failed));
    assert_eq!(manager.load_region_scene(region), last);
    assert_eq!(manager.pending.len(), 1);
    assert_eq!(manager.region_instances.len(), 1);
    let preload = manager.preload_scene(scene);
    assert!(
        manager
            .preload_progress(preload)
            .is_some_and(SceneLoadProgress::is_failed)
    );
}

#[test]
fn retirement_reports_repeated_foreign_edge_and_resumes_after_observer_removal() {
    use nara_ecs::{Commands, On, bevy_ecs::lifecycle::Remove};
    let mut world = World::new();
    world.init_resource::<SceneManager>();
    world.init_resource::<Messages<SceneEvent>>();
    let id = SceneInstanceId::from_raw(1);
    let parent = world.spawn(SceneMember(id)).id();
    let child = world
        .spawn((SceneMember(SceneInstanceId::from_raw(2)), ChildOf(parent)))
        .id();
    let observer = world
        .add_observer(move |event: On<Remove<ChildOf>>, mut commands: Commands| {
            if event.entity == child {
                commands.entity(child).insert(ChildOf(parent));
            }
        })
        .id();
    let mut instance = Instance::loading(AssetId::try_from_bytes([1; 16]).unwrap());
    instance.state = SceneLoadState::Ready;
    world
        .resource_mut::<SceneManager>()
        .instances
        .insert(id, instance);
    unload(&mut world, id);
    assert_eq!(
        world.resource::<SceneManager>().retirement_stall(id),
        Some((parent, child))
    );
    assert!(world.despawn(observer));
    let job = world
        .resource_mut::<SceneManager>()
        .unfinished_retirements
        .remove(&id)
        .unwrap();
    retire(&mut world, id, Some(job));
    assert!(world.get_entity(parent).is_err());
    assert!(world.get_entity(child).is_ok());
    assert!(world.get::<ChildOf>(child).is_none());
}

#[test]
fn migration_checks_private_and_public_uuids_before_detaching() {
    let mut app = nara_app::App::new();
    app.add_plugins((
        nara_reflect::ComponentRegistryPlugin,
        nara_asset::AssetPlugin,
        crate::ScenePlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let source = SceneInstanceId::from_raw(1);
    let destination = SceneInstanceId::from_raw(2);
    for id in [source, destination] {
        let mut entry = Instance::loading(AssetId::try_from_bytes([1; 16]).unwrap());
        entry.state = SceneLoadState::Ready;
        world
            .resource_mut::<SceneManager>()
            .instances
            .insert(id, entry);
    }
    let uuid = EntityUuid::try_from_bytes([2; 16]).unwrap();
    let parent = world.spawn(SceneMember(source)).id();
    let root = world
        .spawn((
            SceneMember(source),
            ChildOf(parent),
            SceneEntityIdentity(LiveEntityAddress {
                instance: source,
                entity: uuid,
            }),
        ))
        .id();
    let child = world
        .spawn((
            SceneMember(source),
            ChildOf(root),
            crate::EntityIdentity(uuid),
        ))
        .id();
    let target = MigrationTarget::Scene(destination);
    assert!(
        matches!(SceneManager::migrate_entity_ownership(world, root, target),
        Err(SceneError::MigrationUuidConflict { uuid: conflict, target: id }) if conflict == uuid && id == destination)
    );
    assert_eq!(world.get::<ChildOf>(root).unwrap().parent(), parent);
    assert_eq!(world.get::<SceneMember>(child), Some(&SceneMember(source)));
    assert!(
        world
            .resource::<SceneManager>()
            .entities(destination)
            .unwrap()
            .is_empty()
    );
}

use super::*;

pub(super) fn commit_scene(
    world: &mut World,
    activation: Activation<'_>,
    prepared: PreparedScene<'_>,
    dependencies: &mut SceneDependencies,
) -> Result<(), SceneError> {
    commit_instance(
        world,
        activation,
        prepared,
        dependencies,
        |_, _| {},
        |_, _| Ok(()),
    )
}

fn membership(instance: SceneInstanceId, entity: EntityUuid) -> (SceneMember, SceneEntityIdentity) {
    (
        SceneMember(instance),
        SceneEntityIdentity(LiveEntityAddress { instance, entity }),
    )
}

pub(super) fn has_required_component(
    world: &World,
    live: Entity,
    component: std::any::TypeId,
) -> bool {
    let Some(id) = world.components().get_id(component) else {
        return false;
    };
    world.get_entity(live).is_ok_and(|entity| {
        entity.contains_id(id)
            && world
                .get_required_components_by_id(id)
                .is_some_and(|required| required.iter_ids().all(|id| entity.contains_id(id)))
    })
}

pub(super) fn commit_instance(
    world: &mut World,
    activation: Activation<'_>,
    mut prepared: PreparedScene<'_>,
    dependencies: &mut SceneDependencies,
    initialize: impl FnOnce(&mut World, &[Entity]),
    validate: impl FnOnce(&World, &BTreeMap<EntityUuid, Entity>) -> Result<(), SceneError>,
) -> Result<(), SceneError> {
    let Activation {
        instance,
        scene_id,
        region,
        generation,
        #[cfg(all(feature = "hot-reload", any(unix, windows)))]
        reload,
        #[cfg(all(feature = "hot-reload", any(unix, windows)))]
        reload_batch,
        parent,
        kind,
        preload,
        retain_on_failure,
        mut inbound_spawns,
        apply_live_origin,
        authored_world_space,
    } = activation;
    let replace = kind.replaces_main();
    let cancelled = || SceneError::ActivationCancelled { scene_id };
    let mut manager = world.resource_mut::<SceneManager>();
    if !manager.instances.contains_key(&instance) {
        return Err(cancelled());
    }
    if manager.unload.contains(&instance) || kind.superseded(&manager) {
        unload(world, instance);
        return Err(cancelled());
    }
    let promotion = replace.then_some(manager.main);
    let superseded = replace.then_some(manager.switching).flatten();
    if superseded == Some(instance) {
        manager.switching = None;
    }

    // Structural edits restart selection. Sample pose and state changes at publication.
    if let Some(region) = region
        && let Some(ledger) = world.get_resource::<PartitionChunkLedger>()
    {
        for inbound in &mut inbound_spawns {
            inbound.record = ledger
                .inbound_record(region, inbound.record.placement)
                .ok_or_else(cancelled)?
                .clone();
        }
    }

    // Preflight UUID disjointness across surviving authored rows and all inbound subtrees
    // BEFORE spawning any entities into `world`.
    {
        let mut seen_uuids: BTreeSet<EntityUuid> = prepared.rows().map(|row| row.id()).collect();
        for inbound in &inbound_spawns {
            for row in inbound.prepared.rows() {
                if !seen_uuids.insert(row.id()) {
                    return Err(SceneError::MigrationUuidConflict {
                        uuid: row.id(),
                        target: instance,
                    });
                }
            }
        }
    }

    // Re-apply the live WorldOriginOffset3d atomically at publish time so any OriginRebase
    // occurring mid-prepare or while waiting on SceneActivationGate remains 100% coherent.
    if apply_live_origin {
        kind.prepare_origin(world, &mut prepared, parent, authored_world_space)?;
    }
    let live_origin = world
        .get_resource::<WorldOriginOffset3d>()
        .copied()
        .unwrap_or_default();
    for inbound in &mut inbound_spawns {
        inbound
            .prepared
            .validate_origin_domains(world, parent, None)?;
        let slot = inbound
            .prepared
            .rows()
            .position(|row| row.id() == inbound.record.template_entity)
            .ok_or_else(cancelled)?;
        let (spatial, exempt) = inbound.prepared.slot_origin_flags(world, slot);
        if spatial {
            let pose = inbound
                .record
                .checked_local_transform(live_origin, exempt)?;
            inbound.prepared.set_transform_rows(vec![(slot, pose)]);
        }
    }

    let expected_ledger_revision = region.and_then(|_| {
        world
            .get_resource::<PartitionChunkLedger>()
            .map(PartitionChunkLedger::stamp)
    });
    let key = region.map(|region| SceneActivationKey::new(region, instance, generation));
    let attempt = world.resource::<SceneManager>().instances[&instance].publish_attempt;
    let source_generation = world.resource::<AssetServer>().runtime_source_generation();
    let lease = dependencies.take_lease(world);
    let mut parents: Vec<_> = prepared
        .rows()
        .map(|row| (row.id(), row.parent()))
        .collect();
    let mut required_components = prepared.expected_components();
    for inbound in &inbound_spawns {
        parents.extend(inbound.prepared.rows().map(|row| (row.id(), row.parent())));
        required_components.extend(inbound.prepared.expected_components());
    }
    let mut entities =
        prepared.spawn_with(world, parent, |uuid| membership(instance, uuid), initialize);
    let mut placements = PlacementRestore::default();
    if let Some(region) = region {
        placements.rows.extend(
            entities
                .iter()
                .map(|(&uuid, &entity)| (PersistentPlacementId::new(region, uuid), entity)),
        );
    }

    // Spawn durable inbound migrated entities (and their authored subtrees) positioned against
    // the exact live WorldOriginOffset3d strictly before Ready!
    let inbound_count = inbound_spawns.len();
    let mut versions = BTreeMap::new();
    let mut inbound_leases = migrate::PlacementLeases::new();
    for inbound in inbound_spawns {
        versions.insert(inbound.record.template_scene, inbound.version);
        let spawned_inbound = inbound.prepared.spawn_with(
            world,
            parent,
            |uuid| membership(instance, uuid),
            |_, _| {},
        );
        let start = placements.rows.len();
        placements.add_subtree(&inbound.record, &spawned_inbound);
        entities.extend(spawned_inbound);
        let lease = Arc::new(inbound.lease);
        for &(p, _) in &placements.rows[start..] {
            inbound_leases.insert(MigratedLeaseKey::Placement(p), lease.clone());
        }
    }

    {
        let mut manager = world.resource_mut::<SceneManager>();
        if let Some(entry) = manager.instances.get_mut(&instance) {
            entry.staged_in_world = true;
        }
        manager.stage(instance, entities);
    }
    world.flush();

    // Run pre-Ready persisted state attachment, typed appliers, and pre-publish hooks strictly
    // BEFORE emitting Ready or updating visit_count / live_entities!
    let mut restored_mutated = 0usize;
    let pre_publish_result: Result<(), SceneError> = (|| {
        restored_mutated = placements
            .apply(world, region, instance)
            .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
        let staged_entities = world
            .resource::<SceneManager>()
            .instances
            .get(&instance)
            .map(|entry| entry.entities.clone())
            .unwrap_or_default();
        let hook_ctx = ScenePrePublishContext {
            region,
            instance,
            scene_id,
            generation,
        };
        ScenePrePublishHooks::run_all(world, &hook_ctx, &staged_entities)
            .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
        Ok(())
    })();
    world.flush();

    let world_id = world.id();
    let manager = world.resource::<SceneManager>();
    let entry = manager.instances.get(&instance).ok_or_else(cancelled)?;
    let result = if let Err(error) = pre_publish_result {
        Err(error)
    } else if region.is_some()
        && expected_ledger_revision
            != world
                .get_resource::<PartitionChunkLedger>()
                .map(PartitionChunkLedger::stamp)
    {
        Err(SceneError::ValidationFailed {
            scene_id,
            message: "partition ledger revision changed during pre-publish restoration".into(),
        })
    } else if manager.unload.contains(&instance)
        || entry.region != region
        || entry.generation != generation
        || region.is_some_and(|r| manager.region_instances.get(&r) != Some(&instance))
        || key.is_some_and(|k| {
            world
                .get_resource::<SceneActivationGate>()
                .is_none_or(|gate| {
                    gate.is_aborted(k)
                        || gate.publish_attempt(k) != attempt
                        || (attempt.is_some() && !gate.is_publish_acked(k))
                })
        })
        || !placements.valid(world)
        || promotion.is_some_and(|previous| manager.main != previous)
        || kind.superseded(manager)
        || (kind == ActivationKind::Transition && transition::staging_cancelled(world))
        || spawn::validate_activation_parent(world, scene_id, parent, replace).is_err()
        || !parents.into_iter().all(|(entity, expected_parent)| {
            let live = entry.entities[&entity];
            let expected_parent = expected_parent.map(|uuid| entry.entities[&uuid]).or(parent);
            world.get::<crate::EntityIdentity>(live) == Some(&crate::EntityIdentity(entity))
                && has_live_identity(world, LiveEntityAddress { instance, entity }, live)
                && world.get::<ChildOf>(live).map(ChildOf::parent) == expected_parent
        })
        || !required_components
            .into_iter()
            .all(|(uuid, ty)| has_required_component(world, entry.entities[&uuid], ty))
    {
        Err(cancelled())
    } else {
        (|| {
            crate::cooked::validate_live_origin_domains(world, &entry.entities, parent)?;
            if world.resource::<AssetServer>().runtime_source_generation() != source_generation
                || versions.values().any(|version| !version.current(world))
            {
                return Err(SceneError::PreloadStale { scene_id });
            }
            if let Some(preload) = preload {
                preload.validate(world, scene_id)?;
            }
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            let needs_dependency_check = reload_batch.is_none();
            #[cfg(not(all(feature = "hot-reload", any(unix, windows))))]
            let needs_dependency_check = true;
            if needs_dependency_check {
                dependencies.validate_ready(world)?;
            }
            validate(world, &entry.entities)
        })()
    };
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    let result = result.and_then(|()| {
        if let Some(batch) = reload_batch {
            batch.commit(world)?;
        }
        Ok(())
    });
    let result = result.and_then(|()| {
        key.zip(world.get_resource::<PartitionChunkLedger>())
            .map(|(k, ledger)| ledger.prepare_region_publish(k))
            .transpose()
            .map_err(SceneError::from)
    });
    let result = result.and_then(|plan| {
        if let Some(plan) = plan {
            let (_, suppressed_despawned, suppressed_migrated) = region
                .map(|r| {
                    world
                        .resource::<PartitionChunkLedger>()
                        .suppressed_authored_for_region(r)
                })
                .unwrap_or_default();
            world
                .resource_mut::<PartitionChunkLedger>()
                .commit_region_publish(
                    plan,
                    &placements,
                    inbound_count,
                    suppressed_despawned,
                    suppressed_migrated,
                    restored_mutated,
                )?;
        }
        Ok(())
    });
    match result {
        Ok(()) => (),
        Err(error) => {
            if region.is_none() && !retain_on_failure && kind != ActivationKind::Transition {
                rollback_sync_staging(world, instance);
            } else if world.resource::<SceneManager>().unload.contains(&instance) {
                rollback_staging(world, instance, false);
            } else {
                rollback_staging(world, instance, retain_on_failure);
            }
            return Err(error);
        }
    };
    // No callbacks between final validation and publication.
    if let (Some(attempt), Some(key)) = (attempt, key)
        && !world
            .resource_mut::<SceneActivationGate>()
            .commit_publish_attempt(key, attempt)
    {
        rollback_staging(world, instance, retain_on_failure);
        return Err(cancelled());
    }
    // Publish the incoming instance before any retirement hook can run.
    if kind == ActivationKind::Transition {
        transition::mark_published(world);
    }
    let mut manager = world.resource_mut::<SceneManager>();
    let entry = manager
        .instances
        .get_mut(&instance)
        .expect("validated instance");
    entry.state = SceneLoadState::Ready;
    entry.lease = Some(lease);
    entry.migrated_leases = inbound_leases;
    #[cfg(all(feature = "hot-reload", any(unix, windows)))]
    {
        entry.reload = reload;
    }
    manager.world = Some(world_id);
    manager.world_revision = manager.world_revision.saturating_add(1);
    manager.pending.remove(&instance);
    if promotion.is_some() {
        if matches!(
            kind,
            ActivationKind::Replace {
                sync_epoch: Some(_)
            }
        ) {
            manager.record_switch();
        }
        if let Some(superseded) = superseded.filter(|&previous| previous != instance)
            && manager.switching == Some(superseded)
        {
            manager.switching = None;
            manager.despawn_scene(superseded);
        }
        manager.main = Some(instance);
    }
    emit(world, SceneEvent::Ready { instance, scene_id });
    if let Some(region) = region {
        emit_lifecycle(
            world,
            SceneChunkLifecycleEvent {
                region,
                instance,
                generation,
                phase: SceneChunkLifecyclePhase::Ready,
            },
        );
    }

    if let Some(Some(previous)) = promotion {
        unload(world, previous);
        if world.resource::<SceneManager>().unload.contains(&instance) {
            unload(world, instance);
        }
    }
    Ok(())
}

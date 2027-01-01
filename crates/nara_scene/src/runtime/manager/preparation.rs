use super::*;

mod inbound;
mod version;
use inbound::advance_inbound_templates;
pub(super) use inbound::template_cursor;
pub(super) use version::{RegionStructure, TemplateVersion};

pub(in crate::runtime) fn update_scenes(world: &mut World) {
    world.resource_scope(|world, mut manager: Mut<SceneManager>| {
        manager.prune_dead_persistent_world(world);
    });
    transition::start_or_cancel(world);
    let mut budget = StepBudgetTracker::from_budget(
        world
            .get_resource::<SceneWorkBudget>()
            .copied()
            .unwrap_or_default(),
    );

    let (retiring, retries) = {
        let mut manager = world.resource_mut::<SceneManager>();
        let retiring = std::mem::take(&mut manager.unload);
        let retries: Vec<_> = manager.unfinished_retirements.keys().copied().collect();
        (retiring, retries)
    };
    for instance in retries {
        let job = world
            .resource_mut::<SceneManager>()
            .unfinished_retirements
            .remove(&instance);
        if let Some(job) = job {
            retire_with_budget(world, instance, Some(job), &mut budget, true);
        }
    }
    for instance in retiring {
        retire_with_budget(world, instance, None, &mut budget, true);
    }

    if !world.resource::<SceneManager>().preloads.is_empty() {
        world.resource_scope(|world, mut manager: Mut<SceneManager>| {
            let source_generation = world.resource::<AssetServer>().runtime_source_generation();
            for preload in manager.preloads.values_mut() {
                preload.advance(world, source_generation);
            }
        });
    }

    let pending = std::mem::take(&mut world.resource_mut::<SceneManager>().pending);
    for (instance, mut request) in pending {
        let manager = world.resource::<SceneManager>();
        // Hooks run while earlier requests are committed and can cancel a request in this batch.
        if manager.unload.contains(&instance) {
            cancel_unpublished_request(world, instance, &mut request);
            continue;
        }
        let Some(entry) = manager.instances.get(&instance) else {
            cancel_unpublished_request(world, instance, &mut request);
            continue;
        };
        let scene_id = entry.scene_id;
        let kind = if manager.switching == Some(instance) {
            ActivationKind::Replace { sync_epoch: None }
        } else {
            ActivationKind::Additive
        };

        if request.region.is_some()
            && request
                .versions
                .values()
                .any(|version| !version.current(world))
        {
            if request.validated {
                fail(
                    world,
                    instance,
                    scene_id,
                    &request,
                    &SceneError::ActivationCancelled { scene_id },
                );
                continue;
            }
            reset_region_publish_gate(&mut request);
            request.versions.clear();
            request.prepare = None;
            request.prepared = None;
            request.scene = None;
            request.preload = None;
            request.prefetches = Default::default();
        }
        // 1. Advance asset & dependency loading if off-world preparation hasn't started yet.
        if request.prepare.is_none() {
            let progress = if request.preload.is_some() {
                request
                    .ready_preload(world, scene_id)
                    .map(|asset| Progress::Ready(asset.clone()))
            } else {
                request.advance(world, scene_id)
            };
            match progress {
                Ok(Progress::Loading(state)) => {
                    if request.region.is_some()
                        && let (Some(handle), Some((_, deps))) =
                            (request.scene, request.prepared.as_ref())
                    {
                        request.versions.insert(
                            scene_id,
                            TemplateVersion::capture(world, handle, deps, false),
                        );
                    }
                    let mut manager = world.resource_mut::<SceneManager>();
                    if let Some(entry) = manager.instances.get_mut(&instance) {
                        entry.state = state;
                        manager.pending.insert(instance, request);
                    }
                    continue;
                }
                Ok(Progress::Ready(asset)) => {
                    match begin_offworld_prepare(world, &asset, &request) {
                        Ok(prepare) => {
                            if request.region.is_some()
                                && let (Some(handle), Some((_, deps))) =
                                    (request.scene, request.prepared.as_ref())
                            {
                                request.versions.insert(
                                    scene_id,
                                    TemplateVersion::capture(world, handle, deps, true),
                                );
                            }
                            request.planned_revision = world
                                .get_resource::<PartitionChunkLedger>()
                                .map(PartitionChunkLedger::stamp);
                            request.structure = RegionStructure::capture(world, request.region);
                            request.prepare = Some(prepare);
                        }
                        Err(error) => {
                            fail(world, instance, scene_id, &request, &error);
                            continue;
                        }
                    }
                }
                Err(error) => {
                    fail(world, instance, scene_id, &request, &error);
                    continue;
                }
            }
        }

        // 2. Advance off-world Preparing / LoadingInboundTemplates / PendingPublish within the
        //    shared global SceneWorkBudget.
        match advance_offworld_prepare(world, instance, scene_id, &mut request, kind, &mut budget) {
            Ok(PrepareAdvance::KeepPending(state)) => {
                let cancelled = {
                    let mut manager = world.resource_mut::<SceneManager>();
                    if manager.unload.contains(&instance) {
                        Some(request)
                    } else {
                        if let Some(entry) = manager.instances.get_mut(&instance) {
                            entry.state = state;
                            manager.pending.insert(instance, request);
                        }
                        None
                    }
                };
                if let Some(mut request) = cancelled {
                    cancel_unpublished_request(world, instance, &mut request);
                }
            }
            Ok(PrepareAdvance::Published | PrepareAdvance::Cancelled) => {}
            Err(error) => fail(world, instance, scene_id, &request, &error),
        }
    }
    prefab::advance_requests(world);
    transition::advance(world);
}

enum PrepareAdvance {
    KeepPending(SceneLoadState),
    Published,
    Cancelled,
}

fn reset_region_publish_gate(request: &mut PendingScene) {
    // Active participant barriers preserve their current ACK across template/structure replans;
    // only an ungated PrePublish needs clearing so re-prepare does not trip !is_publish_pending.
    if request.publish_attempt.is_none() {
        request.pre_publish_emitted = false;
    }
}

fn cancel_unpublished_request(
    world: &mut World,
    instance: SceneInstanceId,
    request: &mut PendingScene,
) {
    if let Some(region) = request.region {
        let key = SceneActivationKey::new(region, instance, request.generation);
        if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
            gate.finish_visit(key, request.publish_attempt);
        }
        if request.pre_publish_emitted {
            emit_lifecycle(
                world,
                SceneChunkLifecycleEvent {
                    region,
                    instance,
                    generation: request.generation,
                    phase: SceneChunkLifecyclePhase::Cancelled,
                },
            );
        }
    }
    let mut manager = world.resource_mut::<SceneManager>();
    manager.unload.remove(&instance);
    manager.pending.remove(&instance);
    if manager.switching == Some(instance) {
        manager.switching = None;
    }
    manager.release_region(instance);
    manager.instances.remove(&instance);
}

fn begin_offworld_prepare(
    world: &World,
    asset: &SceneAsset,
    request: &PendingScene,
) -> Result<PendingPrepare, SceneError> {
    let native = world.resource::<SceneRegistry>().native_registry()?;
    let (suppressed, _, _) = request
        .region
        .and_then(|region| {
            world
                .get_resource::<PartitionChunkLedger>()
                .map(|ledger| ledger.suppressed_authored_for_region(region))
        })
        .unwrap_or_default();
    let decoder = IncrementalScenePrepare::new(
        Arc::clone(&asset.layout),
        &native,
        request.options.unknown_components,
        suppressed,
        None,
    )?;
    Ok(PendingPrepare::Decoding { decoder })
}

fn decode_step(
    decoder: &mut IncrementalScenePrepare,
    budget: &mut StepBudgetTracker,
) -> Result<IncrementalPrepareStep, SceneError> {
    let (columns, _, rows, _) = decoder.progress();
    let result = decoder.step(
        budget.columns_remaining(),
        budget.rows_remaining(),
        &mut || budget.wall_time_exceeded(),
    );
    let (columns_done, rows_done) = match &result {
        Ok(
            IncrementalPrepareStep::Complete {
                columns_done,
                rows_done,
                ..
            }
            | IncrementalPrepareStep::InProgress {
                columns_done,
                rows_done,
                ..
            },
        ) => (*columns_done, *rows_done),
        Err(_) => {
            let (end, total, decoded, _) = decoder.progress();
            // A failed column was attempted but never advanced the completion cursor.
            (end - columns + usize::from(end < total), decoded - rows)
        }
    };
    budget.consume_decode(columns_done, rows_done);
    Ok(result?)
}

fn advance_offworld_prepare(
    world: &mut World,
    instance: SceneInstanceId,
    scene_id: AssetId,
    request: &mut PendingScene,
    kind: ActivationKind,
    budget: &mut StepBudgetTracker,
) -> Result<PrepareAdvance, SceneError> {
    let asset = request
        .prepared
        .as_ref()
        .map(|(asset, _)| asset.clone())
        .ok_or(SceneError::ActivationCancelled { scene_id })?;

    let revision = world
        .get_resource::<PartitionChunkLedger>()
        .map(PartitionChunkLedger::stamp);
    if request.region.is_some() && revision != request.planned_revision {
        let structure = RegionStructure::capture(world, request.region);
        if request.structure != structure {
            if request.validated {
                return Err(SceneError::ActivationCancelled { scene_id });
            }
            reset_region_publish_gate(request);
            request.versions.retain(|&id, _| id == scene_id);
            request.prepare = Some(begin_offworld_prepare(world, &asset, request)?);
            request.structure = structure;
        }
        request.planned_revision = revision;
    }
    // Phase A: Off-world incremental column/row decode.
    if let Some(PendingPrepare::Decoding { decoder }) = request.prepare.as_mut() {
        if !budget.has_decode_budget() {
            let (decoded_columns, total_columns, decoded_rows, total_rows) = decoder.progress();
            return Ok(PrepareAdvance::KeepPending(SceneLoadState::Preparing {
                decoded_columns,
                total_columns,
                decoded_rows,
                total_rows,
            }));
        }
        let step_result = decode_step(decoder, budget)?;
        match step_result {
            IncrementalPrepareStep::InProgress {
                decoded_columns,
                total_columns,
                decoded_rows,
                total_rows,
                ..
            } => {
                return Ok(PrepareAdvance::KeepPending(SceneLoadState::Preparing {
                    decoded_columns,
                    total_columns,
                    decoded_rows,
                    total_rows,
                }));
            }
            IncrementalPrepareStep::Complete { mut prepared, .. } => {
                spawn::offset_roots(&mut prepared, request.options.transform)?;
                world
                    .resource::<SceneRegistry>()
                    .validate_prepared_references(
                        scene_id,
                        world.get_resource::<RuntimeAssetSource>(),
                        request.preload_source.as_ref(),
                        &prepared,
                    )?;
                spawn::validate_activation_parent(
                    world,
                    scene_id,
                    request.options.parent,
                    kind.replaces_main(),
                )?;
                prepared.validate_origin_domains(world, request.options.parent, None)?;
                let (_, dependencies) = request
                    .prepared
                    .as_ref()
                    .ok_or(SceneError::ActivationCancelled { scene_id })?;
                spawn::validate_activation(
                    world,
                    scene_id,
                    &prepared,
                    request.options.parent,
                    kind.replaces_main(),
                    dependencies,
                )?;
                if let Some(validate) = request.validate.take() {
                    request.validated = true;
                    validate(&prepared)
                        .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
                }
                let inbound = request
                    .region
                    .and_then(|region| {
                        world
                            .get_resource::<PartitionChunkLedger>()
                            .map(|ledger| ledger.pending_inbound_for_region(region))
                    })
                    .unwrap_or_default();
                if inbound.is_empty() {
                    request.prepare = Some(PendingPrepare::ReadyToPublish {
                        prepared,
                        inbound_spawns: Vec::new(),
                    });
                } else {
                    request.prepare = Some(PendingPrepare::LoadingInboundTemplates {
                        prepared,
                        template_scenes: inbound.iter().map(|r| r.template_scene).collect(),
                        inbound,
                        template_handles: BTreeMap::new(),
                        template_pins: BTreeMap::new(),
                        template_deps: BTreeMap::new(),
                        cursor: None,
                        next_inbound: 0,
                        inbound_spawns: Vec::new(),
                    });
                }
            }
        }
    }

    // Phase B: Ensure template scenes & dependencies for inbound MigratedInboundRecords are loaded
    // (enables B-first reload after save-while-both-unloaded!).
    if matches!(
        request.prepare,
        Some(PendingPrepare::LoadingInboundTemplates { .. })
    ) {
        let ready = advance_inbound_templates(world, scene_id, &asset, request, budget)?;
        if !ready {
            let (done, total) = match request.prepare.as_ref() {
                Some(PendingPrepare::LoadingInboundTemplates {
                    inbound,
                    next_inbound,
                    ..
                }) => (*next_inbound, inbound.len()),
                _ => (0, 0),
            };
            return Ok(PrepareAdvance::KeepPending(SceneLoadState::Preparing {
                decoded_columns: done,
                total_columns: total,
                decoded_rows: done,
                total_rows: total,
            }));
        }
    }

    // Phase C: PrePublish lifecycle event & SceneActivationGate barrier.
    if matches!(request.prepare, Some(PendingPrepare::ReadyToPublish { .. })) {
        if let Some(region) = request.region {
            let key = SceneActivationKey::new(region, instance, request.generation);
            if world
                .resource::<SceneManager>()
                .retiring_regions
                .contains_key(&region)
            {
                return Ok(PrepareAdvance::KeepPending(SceneLoadState::PendingPublish));
            }
            if !request.pre_publish_emitted {
                request.pre_publish_emitted = true;
                emit_lifecycle(
                    world,
                    SceneChunkLifecycleEvent {
                        region,
                        instance,
                        generation: request.generation,
                        phase: SceneChunkLifecyclePhase::PrePublish,
                    },
                );
                let gated = world
                    .get_resource_mut::<SceneActivationGate>()
                    .is_some_and(|mut gate| gate.prepare_publish(key));
                if gated {
                    let attempt = world
                        .resource::<SceneActivationGate>()
                        .publish_attempt(key)
                        .ok_or(SceneError::ActivationCancelled { scene_id })?;
                    request.publish_attempt = Some(attempt);
                    world
                        .resource_mut::<SceneManager>()
                        .instances
                        .get_mut(&instance)
                        .ok_or(SceneError::ActivationCancelled { scene_id })?
                        .publish_attempt = Some(attempt);
                    return Ok(PrepareAdvance::KeepPending(SceneLoadState::PendingPublish));
                }
            } else if let Some(gate) = world.get_resource::<SceneActivationGate>() {
                if gate.is_aborted(key) {
                    return Err(SceneError::ActivationCancelled { scene_id });
                }
                if gate.publish_attempt(key)
                    != world.resource::<SceneManager>().instances[&instance].publish_attempt
                    || !gate.is_publish_pending(key)
                {
                    return Err(SceneError::ActivationCancelled { scene_id });
                }
                if !gate.is_publish_acked(key) {
                    return Ok(PrepareAdvance::KeepPending(SceneLoadState::PendingPublish));
                }
            }
        }

        let Some(PendingPrepare::ReadyToPublish {
            prepared,
            inbound_spawns,
        }) = request.prepare.take()
        else {
            unreachable!()
        };
        let (_, dependencies) = request
            .prepared
            .as_mut()
            .ok_or(SceneError::ActivationCancelled { scene_id })?;
        if let Err(error) = commit_scene(
            world,
            Activation {
                instance,
                scene_id,
                region: request.region,
                generation: request.generation,
                #[cfg(all(feature = "hot-reload", any(unix, windows)))]
                reload: Some(ReloadScene {
                    scene_id,
                    asset,
                    options: request.options,
                    include_published_root: true,
                }),
                #[cfg(all(feature = "hot-reload", any(unix, windows)))]
                reload_batch: None,
                parent: request.options.parent,
                kind,
                preload: request.preload.as_ref(),
                retain_on_failure: true,
                inbound_spawns,
                apply_live_origin: true,
                authored_world_space: request.authored_world_space,
            },
            prepared,
            dependencies,
        ) {
            if !world
                .resource::<SceneManager>()
                .instances
                .contains_key(&instance)
            {
                cancel_unpublished_request(world, instance, request);
                return Ok(PrepareAdvance::Cancelled);
            }
            return Err(error);
        }
        return Ok(PrepareAdvance::Published);
    }

    Ok(PrepareAdvance::KeepPending(SceneLoadState::PendingPublish))
}

pub(super) fn instantiate_pending(
    world: &mut World,
    instance: Option<SceneInstanceId>,
    scene_id: AssetId,
    asset: &SceneAsset,
    request: &mut PendingScene,
    kind: ActivationKind,
) -> Result<SceneInstanceId, SceneError> {
    let scene = CookedScene::parse(asset.bytes())?;
    let mut prepared = spawn::prepare_scene(
        world,
        scene_id,
        &scene,
        request.options,
        request.preload_source.as_ref(),
    )?;
    spawn::validate_activation_parent(
        world,
        scene_id,
        request.options.parent,
        kind.replaces_main(),
    )?;
    kind.prepare_origin(
        world,
        &mut prepared,
        request.options.parent,
        request.authored_world_space,
    )?;
    let (_, dependencies) = request
        .prepared
        .as_mut()
        .ok_or(SceneError::ActivationCancelled { scene_id })?;
    spawn::validate_activation(
        world,
        scene_id,
        &prepared,
        request.options.parent,
        kind.replaces_main(),
        dependencies,
    )?;
    if let Some(validate) = request.validate.take() {
        validate(&prepared)
            .map_err(|message| SceneError::ValidationFailed { scene_id, message })?;
    }
    let retain_on_failure = instance.is_some();
    let instance = match instance {
        Some(instance) => instance,
        None => world
            .resource_mut::<SceneManager>()
            .reserve_instance(scene_id)?,
    };
    commit_scene(
        world,
        Activation {
            instance,
            scene_id,
            region: request.region,
            generation: request.generation,
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            reload: Some(ReloadScene {
                scene_id,
                asset: asset.clone(),
                options: request.options,
                include_published_root: true,
            }),
            #[cfg(all(feature = "hot-reload", any(unix, windows)))]
            reload_batch: None,
            parent: request.options.parent,
            kind,
            preload: request.preload.as_ref(),
            retain_on_failure,
            inbound_spawns: Vec::new(),
            apply_live_origin: false,
            authored_world_space: request.authored_world_space,
        },
        prepared,
        dependencies,
    )?;
    Ok(instance)
}

fn fail(
    world: &mut World,
    instance: SceneInstanceId,
    scene_id: AssetId,
    request: &PendingScene,
    error: &SceneError,
) {
    let message = error.to_string();
    let failed_inputs = request
        .authored_world_space
        .then(|| request.retry_stamp(world));
    let still_present = {
        let mut manager = world.resource_mut::<SceneManager>();
        manager.release_region(instance);
        manager.pending.remove(&instance);
        if let Some(entry) = manager.instances.get_mut(&instance) {
            entry.state = SceneLoadState::Failed(message.clone());
            entry.failed_inputs = failed_inputs;
            if manager.switching == Some(instance) {
                manager.switching = None;
            }
            true
        } else {
            false
        }
    };
    if let Some(region) = request.region {
        let key = SceneActivationKey::new(region, instance, request.generation);
        if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
            gate.finish_visit(key, request.publish_attempt);
        }
        if still_present {
            emit_lifecycle(
                world,
                SceneChunkLifecycleEvent {
                    region,
                    instance,
                    generation: request.generation,
                    phase: SceneChunkLifecyclePhase::Failed,
                },
            );
        }
    }
    if still_present {
        emit(
            world,
            SceneEvent::Failed {
                instance,
                scene_id,
                message,
            },
        );
    }
}

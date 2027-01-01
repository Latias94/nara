use super::*;

pub(in crate::runtime::manager) fn template_cursor(
    world: &World,
    asset: &SceneAsset,
    record: &MigratedInboundRecord,
    policy: UnknownComponentPolicy,
) -> Result<IncrementalScenePrepare, SceneError> {
    let mut suppressed = world
        .get_resource::<PartitionChunkLedger>()
        .map(|ledger| {
            ledger
                .suppressed_authored_for_region(record.placement.home_region)
                .0
        })
        .unwrap_or_default();
    suppressed.remove(&record.template_entity);
    suppressed.remove(&record.placement.entity);
    let native = world.resource::<SceneRegistry>().native_registry()?;
    Ok(IncrementalScenePrepare::new(
        Arc::clone(&asset.layout),
        &native,
        policy,
        suppressed,
        Some(record.template_entity),
    )?)
}

pub(super) fn advance_inbound_templates(
    world: &mut World,
    scene_id: AssetId,
    self_asset: &SceneAsset,
    request: &mut PendingScene,
    budget: &mut StepBudgetTracker,
) -> Result<bool, SceneError> {
    let options = request.options;
    let preload_source = request.preload_source.as_ref();
    let prefetches = &mut request.prefetches;
    let prepare_slot = &mut request.prepare;
    let Some(PendingPrepare::LoadingInboundTemplates {
        inbound,
        template_scenes,
        template_handles,
        template_pins,
        template_deps,
        cursor,
        next_inbound,
        inbound_spawns,
        ..
    }) = prepare_slot.as_mut()
    else {
        return Ok(true);
    };

    let mut all_ready = true;
    for &template_id in template_scenes.iter() {
        if template_id == scene_id {
            continue;
        }
        let root = AssetProductRef::primary(template_id);
        if template_deps.contains_key(&template_id)
            && request
                .versions
                .get(&template_id)
                .is_some_and(|version| version.complete)
        {
            continue;
        }
        if !template_deps.contains_key(&template_id) {
            template_pins
                .entry(template_id)
                .or_insert_with(|| world.resource::<AssetServer>().acquire_lease(root));
        }
        let requested_now = !template_handles.contains_key(&template_id);
        let handle = match template_handles.get(&template_id).copied() {
            Some(handle) => handle,
            None => {
                let handle = world
                    .resource_mut::<AssetServer>()
                    .load_id::<SceneAsset>(template_id)?;
                template_handles.insert(template_id, handle);
                handle
            }
        };
        if !is_runtime_asset_resident(world, handle.id()) {
            match dependencies::load_state(world, root, handle.id())? {
                Some(nara_asset::LoadState::Loaded | nara_asset::LoadState::Removed)
                    if !requested_now =>
                {
                    return Err(SceneError::LoadFailed {
                        reference: root,
                        message: "the inbound template scene is no longer resident".into(),
                    });
                }
                Some(nara_asset::LoadState::NotResident { reference })
                    if prefetches.advance(world, *reference)? =>
                {
                    world
                        .resource_mut::<AssetServer>()
                        .load_id::<SceneAsset>(template_id)?;
                }
                _ => {}
            }
            all_ready = false;
            continue;
        }
        let template_asset = preload::resident_scene(world, template_id, handle)?;
        if let std::collections::btree_map::Entry::Vacant(slot) = template_deps.entry(template_id) {
            let pin = template_pins
                .remove(&template_id)
                .unwrap_or_else(|| world.resource::<AssetServer>().acquire_lease(root));
            let deps = SceneDependencies::new(
                world,
                root,
                template_asset.asset_dependencies(),
                true,
                options.skip_unregistered_dependencies,
                pin,
                crate::runtime::dependency_validation::optional_scene_products(
                    world,
                    &template_asset,
                )?,
            )?;
            slot.insert(deps);
        }
        let deps = template_deps.get_mut(&template_id).expect("template deps");
        let (loaded, total) = deps.advance(world, Some(prefetches))?;
        if loaded < total {
            all_ready = false;
        } else {
            deps.validate_ready(world)?;
        }
        request.versions.insert(
            template_id,
            TemplateVersion::capture(world, handle, deps, loaded == total),
        );
    }

    if !all_ready {
        return Ok(false);
    }

    while *next_inbound < inbound.len() {
        if !budget.has_decode_budget() {
            return Ok(false);
        }
        let record = &inbound[*next_inbound];
        let template_asset = if record.template_scene == scene_id {
            self_asset.clone()
        } else {
            let handle = template_handles[&record.template_scene];
            preload::resident_scene(world, record.template_scene, handle)?
        };
        if cursor.is_none() {
            *cursor = Some(Box::new(template_cursor(
                world,
                &template_asset,
                record,
                options.unknown_components,
            )?));
        }
        let decoder = cursor.as_mut().expect("inbound cursor");
        let prepared_subtree = match decode_step(decoder, budget)? {
            IncrementalPrepareStep::InProgress { .. } => {
                return Ok(false);
            }
            IncrementalPrepareStep::Complete { prepared, .. } => {
                *cursor = None;
                prepared
            }
        };
        if prepared_subtree.row(record.template_entity).is_none() {
            return Err(SceneError::ValidationFailed {
                scene_id: record.template_scene,
                message: format!(
                    "missing template entity {} for inbound migrated record",
                    record.template_entity
                ),
            });
        }
        world
            .resource::<SceneRegistry>()
            .validate_prepared_references(
                record.template_scene,
                world.get_resource::<RuntimeAssetSource>(),
                preload_source,
                &prepared_subtree,
            )?;
        crate::runtime::dependency_validation::validate_resident_dependencies(
            world,
            record.template_scene,
            &prepared_subtree,
        )?;
        let lease = if let Some(deps) = template_deps.get(&record.template_scene) {
            deps.build_lease(world)
        } else {
            SceneLease::acquire_closure(
                world.resource::<AssetServer>(),
                AssetProductRef::primary(record.template_scene),
                template_asset.asset_dependencies().to_vec(),
            )
        };
        let version = request
            .versions
            .get(&record.template_scene)
            .cloned()
            .ok_or(SceneError::PreloadStale {
                scene_id: record.template_scene,
            })?;
        inbound_spawns.push(PreparedInboundSpawn {
            version,
            record: record.clone(),
            prepared: prepared_subtree,
            lease,
        });
        *next_inbound += 1;
    }

    *prefetches = Default::default();
    let Some(PendingPrepare::LoadingInboundTemplates {
        prepared,
        inbound_spawns,
        ..
    }) = prepare_slot.take()
    else {
        unreachable!()
    };
    *prepare_slot = Some(PendingPrepare::ReadyToPublish {
        prepared,
        inbound_spawns,
    });
    Ok(true)
}

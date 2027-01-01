use super::*;

pub(in crate::document) fn revert(
    scene: &mut SceneDocument,
    edit: &PrefabFieldOverride,
    registry: &EditorRegistry,
    library: &Library,
) -> Result<(), EditorError> {
    revert_to_layer(scene, edit, PrefabLayerTarget::Immediate, registry, library)
}

pub(in crate::document) fn revert_to_layer(
    scene: &mut SceneDocument,
    edit: &PrefabFieldOverride,
    target: PrefabLayerTarget,
    registry: &EditorRegistry,
    library: &Library,
) -> Result<(), EditorError> {
    matching_override(scene, edit)?;
    if target == PrefabLayerTarget::Immediate {
        if !edit.includes_geometry() {
            OverrideMaps::consumer(scene, edit.instance)?.remove(&edit.address);
            return Ok(());
        }
        let expanded =
            expand_preview(scene, library, registry)?.ok_or(EditorError::StalePrefabOverride)?;
        return clear_applied_overrides(scene, edit, registry, &expanded);
    }

    // Revert to a deeper layer (`Asset(id)` or `RootBase`): read the effective value at that
    // target layer, clear the local override if it already matches the immediate parent, or write
    // an override restoring the target layer's value.
    let expanded =
        expand_preview(scene, library, registry)?.ok_or(EditorError::StalePrefabOverride)?;
    let catalog = registry.catalog();
    let chain = resolve_layer_chain(scene, library, edit.instance, edit.asset, &edit.path)?;
    let target_index = target.index(&chain)?;
    let target_step = &chain[target_index];
    let target_doc = library
        .get(&target_step.asset)
        .ok_or(EditorError::MissingPrefab(target_step.asset))?;
    let target_expanded = expand_preview(target_doc, library, registry)?;
    let target_view = target_expanded
        .as_deref()
        .map_or(target_doc, |e| &e.document);
    let target_entity = relative_entity(
        target_doc,
        target_expanded.as_deref(),
        target_step.relative_child_path,
    )
    .ok_or(EditorError::StalePrefabOverride)?;

    let schema = registry.editable(edit.path.component())?;
    let target_record = target_entity
        .components
        .get(edit.path.component())
        .ok_or(EditorError::StalePrefabOverride)?;
    let target_component = known(edit.path.component(), target_record, schema)?;
    let mut target_val = target_component.read_path_with_schema(edit.path.field(), schema)?;
    let mut target_geometry = edit
        .includes_geometry()
        .then(|| collider::geometry(edit.path.component(), target_component));

    // First remove the local override to see what the immediate parent provides.
    clear_applied_overrides(scene, edit, registry, &expanded)?;
    let without_local =
        expand_preview(scene, library, registry)?.ok_or(EditorError::StalePrefabOverride)?;
    let without_target =
        resolve_consumer_entity(scene, &without_local, edit.instance, edit.path.child_path())
            .ok_or(EditorError::StalePrefabOverride)?;

    // Copy any asset aliases referenced by the reverted target value (and collider geometry) from
    // `target_view` / `target_doc` / `library` into `scene.assets`.
    let copy_from_sources =
        |dest: &mut SceneDocument, val: &ComponentValue, shape: Option<&ComponentValueShape>| {
            visit_assets(val, shape, &mut |asset_id| {
                if dest.assets.values().any(|entry| entry.id == asset_id) {
                    return;
                }
                if let Some(record) = target_view
                    .assets
                    .values()
                    .chain(target_doc.assets.values())
                    .chain(library.values().flat_map(|d| d.assets.values()))
                    .find(|entry| entry.id == asset_id)
                {
                    declare_asset(&mut dest.assets, record.clone());
                } else if let Some(hint) = target_expanded
                    .as_deref()
                    .and_then(|exp| exp.asset_hints.get(&asset_id))
                {
                    declare_asset(
                        &mut dest.assets,
                        SceneAssetRecord {
                            id: asset_id,
                            hint: hint.clone(),
                        },
                    );
                }
            });
        };

    // Remap EntityRefs from `target_step`'s local namespace into the consumer's override namespace.
    let outermost_mount_asset = target_step.outermost_asset(&chain);
    let scope = OverrideScope::consumer(scene, &without_local, edit.instance);
    let remap_from_target = |val: &mut ComponentValue| -> Result<(), EditorError> {
        if matches!(scope, OverrideScope::Document) {
            return Ok(());
        }
        remap_references(val, &mut |reference| {
            if let Some(expanded_id) = without_local
                .expanded_entity_reference_in(
                    target_step.expanded_mount,
                    target_step.asset,
                    reference,
                )
                .or_else(|| {
                    without_local.expanded_entity_reference_in(
                        target_step.expanded_mount,
                        outermost_mount_asset,
                        reference,
                    )
                })
            {
                return without_local
                    .override_entity_reference(edit.instance, expanded_id)
                    .ok_or(EditorError::PrefabReferenceScope(expanded_id));
            }
            Ok(reference)
        })
    };

    let field_shape = edit.path.value_shape(catalog)?;
    copy_from_sources(scene, &target_val, field_shape.as_deref());
    remap_from_target(&mut target_val)?;
    if let Some(ComponentValue::Map(fields)) = target_geometry.as_mut() {
        for (name, v) in fields {
            let fp = ComponentFieldPath::from_fields([name.as_str()]);
            let shape = schema
                .fields()
                .iter()
                .find(|f| f.path() == &fp)
                .map(|f| f.shape());
            copy_from_sources(scene, v, shape);
            remap_from_target(v)?;
        }
    }

    let mut immediate_val =
        resolve_consumer_value(scene, &without_local, edit.instance, &edit.path, catalog)?;
    scope.remap_in_place(&mut immediate_val)?;
    let immediate_matches = if let Some(ref geometry) = target_geometry {
        let mut immediate_geom = without_target
            .components
            .get(edit.path.component())
            .and_then(SceneComponent::value)
            .map(|v| collider::geometry(edit.path.component(), v));
        if let Some(geometry) = &mut immediate_geom {
            scope.remap_in_place(geometry)?;
        }
        nara_reflect::same_representation(&immediate_val, &target_val)
            && immediate_geom
                .as_ref()
                .is_some_and(|g| nara_reflect::same_representation(g, geometry))
    } else {
        nara_reflect::same_representation(&immediate_val, &target_val)
    };
    if immediate_matches {
        return Ok(());
    }

    // Immediate parent shadows the target layer; write override(s) restoring `target_val` (and
    // collider geometry companion fields when reverting a collider discriminator).
    let assets = scene.assets.clone();
    let context = OverrideContext {
        scope,
        catalog,
        assets: &assets,
    };
    let write_reverted =
        |scene: &mut SceneDocument, path: &PrefabOverridePath, val: &ComponentValue| {
            write_override_into_maps(
                OverrideMaps::consumer(scene, edit.instance)?,
                Some(without_target),
                context,
                path,
                val,
            )
        };
    write_reverted(scene, &edit.path, &target_val)?;
    if let Some(geometry) = &target_geometry
        && let Some(fields) = geometry.as_map()
    {
        for (name, v) in fields {
            let geom_path = PrefabOverridePath::new(
                edit.path.child_path().iter().copied(),
                edit.path.component().clone(),
                ComponentFieldPath::from_fields([name.as_str()]),
            )?;
            write_reverted(scene, &geom_path, v)?;
        }
    }
    Ok(())
}

pub(super) fn clear_applied_overrides(
    scene: &mut SceneDocument,
    edit: &PrefabFieldOverride,
    registry: &EditorRegistry,
    expanded: &ExpandedScene,
) -> Result<(), EditorError> {
    let catalog = registry.catalog();
    let path = edit.path();
    let geometry = if edit.includes_geometry() {
        Some(applied_value_with_catalog(
            scene,
            expanded,
            edit.instance,
            path,
            catalog,
        )?)
    } else {
        None
    };
    let scope = OverrideScope::consumer(scene, expanded, edit.instance);
    let mut maps = OverrideMaps::consumer(scene, edit.instance)?;
    maps.remove(&edit.address);
    if let Some(geometry) = &geometry {
        maps.overrides.retain(|address, _| {
            let remove = scope.parse(address, catalog).is_ok_and(|other| {
                other.child_path() == path.child_path()
                    && other.component() == path.component()
                    && matches!(
                        other.field().segments().first(),
                        Some(ComponentFieldPathSegment::Field(field))
                            if field == "mesh" || geometry.get(field).is_some()
                    )
            });
            if remove {
                maps.override_baselines.remove(address);
            }
            !remove
        });
    }
    Ok(())
}

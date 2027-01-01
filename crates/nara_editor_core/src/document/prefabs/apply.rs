use super::*;

impl EditorSession {
    pub(in crate::document) fn prepare_override_to_layer(
        &self,
        edit: &PrefabFieldOverride,
        layer_target: PrefabLayerTarget,
    ) -> Result<PreparedMultiLayerApply, EditorError> {
        let (expanded, path, mut value) = self.editable_override(edit)?;
        let schema = self.registry.editable(path.component())?;
        let catalog = self.registry.catalog();

        let chain = resolve_layer_chain(
            &self.document.scene,
            &self.prefabs,
            edit.instance,
            edit.asset,
            &path,
        )?;
        let target_index = layer_target.index(&chain)?;
        let target_step = &chain[target_index];
        let target_asset = target_step.asset;
        let original = self
            .prefabs
            .get(&target_asset)
            .ok_or(EditorError::MissingPrefab(target_asset))?;
        let mut upstream = original.clone();
        // Compare with the consumer's original value, before remapping entity references.
        let expected = if edit.includes_geometry() {
            applied_value_with_catalog(
                &self.document.scene,
                expanded,
                edit.instance,
                &path,
                catalog,
            )?
        } else {
            value.clone()
        };

        let outermost_mount_asset = target_step.outermost_asset(&chain);
        let upstream_concrete_rows: BTreeSet<EntityUuid> =
            effective_local_entity_ids(target_asset, &self.prefabs);

        // Reverse-map EntityRefs upward into `target_asset`'s namespace. Reject any reference to a
        // consumer-private entity or intermediate variant-added entity that cannot be represented
        // in `target_asset`.
        let nested_instance_for_remap = if !target_step.is_variant {
            let target_row = row(&upstream, target_step.local_entity);
            let nested_expanded =
                if target_step.relative_child_path.first() == Some(&target_step.local_entity) {
                    expanded.resolve_target(edit.instance, &path.child_path()[..1])
                } else {
                    expanded.resolve_target(edit.instance, &[])
                };
            target_row
                .and_then(|r| r.prefab.as_ref())
                .zip(nested_expanded)
                .map(|(inst, row)| (inst.asset, row.id))
        } else {
            None
        };

        remap_references(&mut value, &mut |reference| {
            if let Some(local) = expanded.local_entity_reference_in(
                target_step.expanded_mount,
                target_asset,
                reference,
            ) {
                return Ok(local);
            }
            if outermost_mount_asset != target_asset
                && let Some(local) = expanded.local_entity_reference_in(
                    target_step.expanded_mount,
                    outermost_mount_asset,
                    reference,
                )
                && upstream_concrete_rows.contains(&local)
            {
                return Ok(local);
            }
            if let Some(local) = nested_instance_for_remap.and_then(|(asset, inst)| {
                expanded.local_entity_reference_in(inst, asset, reference)
            }) {
                return Ok(local);
            }
            // Consumer-private entities and unresolved generated IDs cannot cross the mount.
            let scene = &self.document.scene;
            let private = scene
                .variant
                .as_ref()
                .map_or(&scene.entities, |v| &v.added_children);
            if expanded.provenance.contains_key(&reference)
                || upstream_concrete_rows.contains(&reference)
                || private.iter().any(|row| row.id == reference)
            {
                return Err(EditorError::PrefabReferenceScope(reference));
            }
            Ok(reference)
        })?;

        let shape = path.value_shape(catalog)?;
        copy_asset_aliases(
            &mut upstream,
            &self.document.scene,
            &value,
            shape.as_deref(),
        );

        // Apply the value into `upstream` (handles both concrete prefabs and PrefabVariants!).
        if upstream.variant.is_some() {
            apply_value_to_variant(
                &mut upstream,
                &self.prefabs,
                &self.registry,
                target_step.relative_child_path,
                VariantEdit {
                    schema,
                    field: path.field(),
                    value: &value,
                    collider_geometry: edit.includes_geometry().then_some(&expected),
                },
            )?;
        } else {
            let upstream_entity = target_step.local_entity;
            let nested_path = target_step.nested_path();
            let target = row(&upstream, upstream_entity)
                .ok_or(EditorError::MissingEntity(upstream_entity))?;
            let use_nested_override = target.prefab.is_some()
                && (!nested_path.is_empty() || !has_local_component(target, path.component()));

            if collider::is_collider(schema.id()) {
                let projection = expand_preview(&upstream, &self.prefabs, &self.registry)?;
                let target_row_proj = if use_nested_override {
                    projection
                        .as_ref()
                        .and_then(|p| p.resolve_target(upstream_entity, nested_path))
                        .ok_or(EditorError::StalePrefabOverride)?
                } else if nested_path.is_empty() {
                    target_row(&upstream, projection.as_deref(), upstream_entity)?
                } else {
                    return Err(EditorError::InheritedPrefabChild);
                };
                let entity = target_row_proj.id;
                let source = target_row_proj
                    .components
                    .get(schema.id())
                    .ok_or(EditorError::StalePrefabOverride)?;
                let mut next = known(schema.id(), source, schema)?.clone();
                let instance_value = resolve_consumer_entity(
                    &self.document.scene,
                    expanded,
                    edit.instance,
                    path.child_path(),
                )
                .and_then(|row| row.components.get(schema.id()))
                .and_then(SceneComponent::value)
                .ok_or(EditorError::StalePrefabOverride)?;
                if collider::mesh_slot(schema.id(), path.field())
                    && !crate::ColliderProduct::for_value(&next)
                        .zip(crate::ColliderProduct::for_value(instance_value))
                        .is_some_and(|(required, provided)| required.accepts(provided))
                {
                    return Err(nara_reflect::ComponentCodecError::invalid_field("mesh", "a product compatible with the prefab shape. Apply the shape and geometry together").into());
                }
                for (name, v) in collider::companions(&next, schema.id(), path.field(), &value)? {
                    next.set_path_with_schema(&ComponentFieldPath::from_fields([name]), v, schema)?;
                }
                next.set_path_with_schema(path.field(), value.clone(), schema)?;
                if collider::discriminator(schema.id(), path.field()) {
                    let geometry = collider::geometry(schema.id(), instance_value);
                    for (name, v) in geometry.as_map().ok_or(EditorError::StalePrefabOverride)? {
                        let field = ComponentFieldPath::from_fields([name.as_str()]);
                        check_editable_field(schema, &field)?;
                        let shape = schema
                            .fields()
                            .iter()
                            .find(|f| f.path() == &field)
                            .map(|f| f.shape());
                        copy_asset_aliases(&mut upstream, &self.document.scene, v, shape);
                        next.set_path_with_schema(&field, v.clone(), schema)?;
                    }
                }
                validate_component_value(schema, &next)?;
                crate::document::edits::validate_compact_assets(schema, &next)?;
                collider::validate(schema.id(), &next)?;
                set_component(
                    &mut upstream,
                    &self.prefabs,
                    &self.registry,
                    projection.as_ref(),
                    entity,
                    schema.id(),
                    &SceneComponent::known(schema.version(), next),
                )?;
            } else if use_nested_override {
                let projected = expand_preview(&upstream, &self.prefabs, &self.registry)?
                    .ok_or(EditorError::NotPrefabInstance(upstream_entity))?;
                let nested = PrefabOverridePath::new(
                    nested_path.iter().copied(),
                    path.component().clone(),
                    path.field().clone(),
                )?;
                write_override(
                    &mut upstream,
                    upstream_entity,
                    &nested,
                    &projected,
                    &self.registry,
                    &value,
                )?;
            } else {
                if !nested_path.is_empty() {
                    return Err(EditorError::InheritedPrefabChild);
                }
                let target = row_mut(&mut upstream, upstream_entity)?;
                let records = match &mut target.prefab {
                    Some(instance) if instance.added_components.contains_key(path.component()) => {
                        &mut instance.added_components
                    }
                    _ => &mut target.components,
                };
                set_record_field(records, schema, upstream_entity, path.field(), &value)?;
            }
        }

        // Clear shadowed overrides in every intermediate layer between `consumer` and `target_step`.
        let mut intermediate_updates = Vec::new();
        let mut library = self.prefabs.clone();
        library.insert(target_asset, upstream.clone());
        for step in chain[..target_index].iter().rev() {
            let Some(inter_orig) = self.prefabs.get(&step.asset) else {
                return Err(EditorError::MissingPrefab(step.asset));
            };
            let mut inter_next = inter_orig.clone();
            let cleared = clear_shadowed_override_in_layer(
                &mut inter_next,
                step,
                &path,
                &library,
                &self.registry,
            )?;
            if cleared {
                inter_next.validate()?;
                library.insert(step.asset, inter_next.clone());
                intermediate_updates.push((step.asset, inter_next));
            }
        }
        intermediate_updates.reverse();

        // Clear the applied override in the consumer document.
        let mut after = self.document.scene.clone();
        clear_applied_overrides(&mut after, edit, &self.registry, expanded)?;
        upstream.validate()?;
        let preview = expand_preview(&after, &library, &self.registry)?;
        let observed = applied_value_with_catalog(
            &after,
            preview.as_deref().ok_or(EditorError::StalePrefabOverride)?,
            edit.instance,
            &path,
            catalog,
        )?;
        if observed != expected {
            return Err(EditorError::PrefabApplyChangedValue);
        }
        let target_source = source_path(&chain);
        Ok(PreparedMultiLayerApply {
            target_asset,
            target_after: upstream,
            intermediate_updates,
            consumer_after: after,
            path,
            target_source,
            expected,
        })
    }
}

struct VariantEdit<'a> {
    schema: &'a ComponentSchema,
    field: &'a ComponentFieldPath,
    value: &'a ComponentValue,
    collider_geometry: Option<&'a ComponentValue>,
}

fn apply_value_to_variant(
    doc: &mut SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
    relative_child_path: &[EntityUuid],
    edit: VariantEdit<'_>,
) -> Result<(), EditorError> {
    let VariantEdit {
        schema,
        field,
        value,
        collider_geometry,
    } = edit;
    let catalog = registry.catalog();
    let variant_base_asset = doc
        .variant
        .as_ref()
        .ok_or(EditorError::StalePrefabOverride)?
        .base_prefab;
    // If targeting an entity added directly inside this variant's `added_children`, edit it directly
    // when it is not forwarding into a nested mount.
    if let [first] = relative_child_path
        && let Some(variant) = doc.variant.as_mut()
        && let Some(added) = variant.added_children.iter_mut().find(|r| r.id == *first)
        && has_local_component(added, schema.id())
    {
        let records = match &mut added.prefab {
            Some(inst) if inst.added_components.contains_key(schema.id()) => {
                &mut inst.added_components
            }
            _ => &mut added.components,
        };
        return set_record_field(records, schema, *first, field, value);
    }

    let current_expanded = expand_preview(doc, prefabs, registry)?;
    // Applying from a scene into a variant must use the same mount and relative
    // address as an edit made directly in the variant's Inspector.
    if let [mount, rest @ ..] = relative_child_path
        && authored_mount(doc, *mount).is_some()
    {
        let expanded = current_expanded
            .as_deref()
            .ok_or(EditorError::StalePrefabOverride)?;
        let target = expanded
            .resolve_target(*mount, rest)
            .ok_or(EditorError::StalePrefabOverride)?;
        let mut destination =
            Destination::resolve(doc, registry, Some(expanded), target.id, schema)?;
        destination.set_field(field, value)?;
        if let Some(fields) = collider_geometry.and_then(ComponentValue::as_map) {
            for (name, value) in fields {
                destination.set_field(&ComponentFieldPath::from_fields([name.as_str()]), value)?;
            }
        }
        return Ok(());
    }
    let current_target = current_expanded
        .as_deref()
        .and_then(|exp| {
            let root = exp
                .document
                .entities
                .iter()
                .find(|r| r.parent.is_none())?
                .id;
            resolve_variant_expanded_entity(exp, root, relative_child_path).cloned()
        })
        .or_else(|| {
            prefabs.get(&variant_base_asset).and_then(|base_doc| {
                let base_exp = expand_preview(base_doc, prefabs, registry).ok().flatten();
                relative_entity(
                    base_exp.as_deref().map_or(base_doc, |e| &e.document),
                    None,
                    relative_child_path,
                )
                .cloned()
            })
        });

    let context = OverrideContext {
        scope: OverrideScope::Document,
        assets: &doc.assets,
        catalog,
    };
    let variant = doc
        .variant
        .as_mut()
        .ok_or(EditorError::StalePrefabOverride)?;
    let mut write = |field, value: &ComponentValue| {
        let path = PrefabOverridePath::new(
            relative_child_path.iter().copied(),
            schema.id().clone(),
            field,
        )?;
        write_override_into_maps(
            OverrideMaps::variant(variant),
            current_target.as_ref(),
            context,
            &path,
            value,
        )
    };
    write(field.clone(), value)?;
    if let Some(fields) = collider_geometry.and_then(ComponentValue::as_map) {
        for (name, v) in fields {
            write(ComponentFieldPath::from_fields([name.as_str()]), v)?;
        }
    }
    Ok(())
}

fn clear_shadowed_override_in_layer(
    doc: &mut SceneDocument,
    step: &LayerStep<'_>,
    applied_path: &PrefabOverridePath,
    library: &Library,
    registry: &EditorRegistry,
) -> Result<bool, EditorError> {
    let catalog = registry.catalog();
    let delegated_root = doc.variant.as_ref().and_then(|_| {
        variant_base(doc, library)?
            .entities
            .iter()
            .find(|row| row.parent.is_none() && row.prefab.is_some())
            .map(|row| row.id)
    });
    fn normalize_child_path(
        cp: &[EntityUuid],
        delegated_root: Option<EntityUuid>,
    ) -> &[EntityUuid] {
        if let Some(root) = delegated_root
            && let Some(stripped) = cp.strip_prefix(&[root])
        {
            return stripped;
        }
        cp
    }
    let matches_target = |address: &str, expected_child_path: &[EntityUuid]| {
        PrefabOverridePath::parse(address, catalog).is_ok_and(|existing| {
            normalize_child_path(existing.child_path(), delegated_root)
                == normalize_child_path(expected_child_path, delegated_root)
                && existing.component() == applied_path.component()
                && existing
                    .field()
                    .segments()
                    .starts_with(applied_path.field().segments())
        })
    };
    let sub_path = match OverrideOwner::resolve(doc, step.local_entity) {
        Some(OverrideOwner::Mount(_)) => step.nested_path(),
        Some(OverrideOwner::Variant) => step.relative_child_path,
        None => return Ok(false),
    };
    let maps = OverrideMaps::consumer(doc, step.local_entity)?;
    let before = maps.overrides.len();
    maps.overrides.retain(|addr, _| {
        if !matches_target(addr, sub_path) {
            return true;
        }
        maps.override_baselines.remove(addr);
        false
    });
    Ok(before != maps.overrides.len())
}

fn effective_local_entity_ids(asset: AssetId, library: &Library) -> BTreeSet<EntityUuid> {
    let mut visited = BTreeSet::from([asset]);
    let mut layers = Vec::new();
    let mut current = match library.get(&asset) {
        Some(doc) => doc,
        None => return BTreeSet::new(),
    };
    while let Some(variant) = &current.variant {
        if layers.len() >= MAX_PREFAB_VARIANT_DEPTH || !visited.insert(variant.base_prefab) {
            return BTreeSet::new();
        }
        layers.push(variant);
        current = match library.get(&variant.base_prefab) {
            Some(doc) => doc,
            None => return BTreeSet::new(),
        };
    }
    let mut ids: BTreeSet<EntityUuid> = current.entities.iter().map(|r| r.id).collect();
    for variant in layers.into_iter().rev() {
        for removed in &variant.removed_children {
            ids.remove(removed);
        }
        for added in &variant.added_children {
            ids.insert(added.id);
        }
    }
    ids
}

fn write_override(
    scene: &mut SceneDocument,
    instance: EntityUuid,
    path: &PrefabOverridePath,
    expanded: &ExpandedScene,
    registry: &EditorRegistry,
    value: &ComponentValue,
) -> Result<(), EditorError> {
    let catalog = registry.catalog();
    let assets = scene.assets.clone();
    let target_row = expanded.resolve_target(instance, path.child_path());
    let inst = instance_mut(scene, instance)?;
    write_override_into_maps(
        OverrideMaps::mount(inst),
        target_row,
        OverrideContext {
            scope: OverrideScope::Mount(expanded, instance),
            catalog,
            assets: &assets,
        },
        path,
        value,
    )
}

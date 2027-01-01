use super::*;

enum Storage<'a> {
    Records(
        EntityUuid,
        &'a mut BTreeMap<ComponentTypeId, SceneComponent>,
    ),
    Mount(&'a mut PrefabInstance),
    Variant(&'a mut PrefabVariant),
}

/// Resolve once per edit, including all companion fields and component differences.
pub(in crate::document) struct Destination<'a> {
    storage: Storage<'a>,
    context: OverrideContext<'a>,
    target: Option<&'a SceneEntity>,
    child_path: Vec<EntityUuid>,
    schema: &'a ComponentSchema,
    in_variant: bool,
}

impl<'a> Destination<'a> {
    pub(in crate::document) fn resolve(
        scene: &'a mut SceneDocument,
        registry: &'a EditorRegistry,
        inherited: Option<&'a ExpandedScene>,
        entity: EntityUuid,
        schema: &'a ComponentSchema,
    ) -> Result<Self, EditorError> {
        let in_variant = scene.variant.is_some();
        let origin = inherited.and_then(|expanded| expanded.provenance.get(&entity));
        let owner = origin.map_or(entity, |origin| origin.instance);
        let override_owner = OverrideOwner::resolve(scene, owner);
        let mut context = OverrideContext {
            scope: OverrideScope::Document,
            catalog: registry.draft_catalog(),
            assets: &scene.assets,
        };
        let missing = || EditorError::MissingEntity(entity);
        let Some(expanded) = inherited else {
            let index = authored_index(scene, entity)?;
            return Ok(Self {
                storage: Storage::Records(entity, &mut scene.entities[index].components),
                context,
                target: None,
                child_path: Vec::new(),
                schema,
                in_variant,
            });
        };
        let (row, target, child_path) = if in_variant {
            let variant = scene.variant.as_mut().ok_or_else(missing)?;
            let target = row(&expanded.document, entity).ok_or_else(missing)?;
            let added = &variant.added_children;
            if let Some(index) = added.iter().position(|r| r.id == entity) {
                (&mut variant.added_children[index], target, Vec::new())
            } else if let (Some(origin), Some(OverrideOwner::Mount(index))) =
                (origin, override_owner)
            {
                (
                    &mut variant.added_children[index],
                    target,
                    origin.child_path.clone(),
                )
            } else {
                let root = expanded
                    .document
                    .entities
                    .iter()
                    .find(|r| r.parent.is_none())
                    .ok_or_else(missing)?;
                return Ok(Self {
                    storage: Storage::Variant(variant),
                    context,
                    target: Some(target),
                    child_path: variant_relative_path(expanded, root.id, entity),
                    schema,
                    in_variant,
                });
            }
        } else {
            let origin = origin.ok_or_else(missing)?;
            let target = expanded
                .resolve_target(owner, &origin.child_path)
                .ok_or_else(missing)?;
            let Some(OverrideOwner::Mount(index)) = override_owner else {
                return Err(EditorError::NotPrefabInstance(owner));
            };
            (
                &mut scene.entities[index],
                target,
                origin.child_path.clone(),
            )
        };
        let storage = if let Some(mount) = &mut row.prefab {
            context.scope = OverrideScope::Mount(expanded, row.id);
            if child_path.is_empty() && row.components.contains_key(schema.id()) {
                Storage::Records(row.id, &mut row.components)
            } else if child_path.is_empty() && mount.added_components.contains_key(schema.id()) {
                Storage::Records(row.id, &mut mount.added_components)
            } else {
                Storage::Mount(mount)
            }
        } else if in_variant && child_path.is_empty() {
            Storage::Records(row.id, &mut row.components)
        } else {
            return Err(EditorError::NotPrefabInstance(owner));
        };
        Ok(Self {
            storage,
            context,
            target: Some(target),
            child_path,
            schema,
            in_variant,
        })
    }

    pub(in crate::document) fn current(&self) -> Result<&ComponentValue, EditorError> {
        let (entity, records) = match (&self.storage, self.target) {
            (_, Some(target)) => (target.id, &target.components),
            (Storage::Records(id, records), None) => (*id, &**records),
            _ => return Err(EditorError::StalePrefabOverride),
        };
        let component = self.schema.id();
        let record = records
            .get(component)
            .ok_or_else(|| EditorError::MissingComponent {
                entity,
                component: component.clone(),
            })?;
        known(component, record, self.schema)
    }

    pub(in crate::document) fn set_field(
        &mut self,
        path: &ComponentFieldPath,
        value: &ComponentValue,
    ) -> Result<(), EditorError> {
        let schema = self.schema;
        if !collider::is_collider(schema.id()) {
            return self.write_field(path, value);
        }
        let current = self.current()?;
        let companions = collider::companions(current, schema.id(), path, value)?;
        if companions.is_empty() {
            return self.write_field(path, value);
        }
        // A shape and its companion fields form one candidate. Validating either
        // against the old shape in isolation can reject a legal transition.
        let mut changed = current.clone();
        for (name, companion) in &companions {
            let other = ComponentFieldPath::from_fields([*name]);
            check_editable_field(schema, &other)?;
            changed.set_path_with_schema(&other, companion.clone(), schema)?;
        }
        changed.set_path_with_schema(path, value.clone(), schema)?;
        validate_change(schema, current, &changed)?;
        if let Storage::Records(_, records) = &mut self.storage {
            self.context.scope.remap_in_place(&mut changed)?;
            records.insert(
                schema.id().clone(),
                SceneComponent::known(schema.version(), changed),
            );
            return Ok(());
        }
        for (name, companion) in companions {
            self.store(&ComponentFieldPath::from_fields([name]), &companion, None)?;
        }
        self.store(path, value, None)
    }

    pub(in crate::document) fn patch_list(
        &mut self,
        path: &ComponentFieldPath,
        patch: &KeyedListPatch,
        result: &ComponentValue,
    ) -> Result<(), EditorError> {
        self.store(path, result, Some(patch))
    }

    fn write_field(
        &mut self,
        path: &ComponentFieldPath,
        value: &ComponentValue,
    ) -> Result<(), EditorError> {
        if self.target.is_none() {
            return self.store(path, value, None);
        }
        let schema = self.schema;
        let current = self.current()?;
        let canonical = current
            .canonicalize_path_with_schema(path, schema)
            .unwrap_or_else(|_| path.clone());
        if current
            .read_path_with_schema(&canonical, schema)
            .is_ok_and(|cur| cur == *value)
        {
            return Ok(());
        }
        let mut changed = current.clone();
        changed.set_path_with_schema(&canonical, value.clone(), schema)?;
        validate_change(schema, current, &changed)?;
        self.store(&canonical, value, None)
    }

    fn store(
        &mut self,
        path: &ComponentFieldPath,
        value: &ComponentValue,
        patch: Option<&KeyedListPatch>,
    ) -> Result<(), EditorError> {
        let component = self.schema.id();
        let scope = self.context.scope;
        // Both full values and deltas start in the expanded namespace.
        let value = scope.remap(value)?;
        let maps = match &mut self.storage {
            Storage::Records(id, records) => {
                return set_record_field(records, self.schema, *id, path, &value);
            }
            Storage::Mount(mount) => OverrideMaps::mount(mount),
            Storage::Variant(variant) => OverrideMaps::variant(variant),
        };
        let path = PrefabOverridePath::new(
            self.child_path.iter().copied(),
            component.clone(),
            path.clone(),
        )?;
        if let Some(patch) = patch {
            let patch = scope.remap_patch(patch)?;
            store_keyed_list_patch_into_maps(
                maps,
                self.target.ok_or(EditorError::StalePrefabOverride)?,
                self.context,
                &path,
                &patch,
                &value,
            )
        } else {
            write_override_into_maps(maps, self.target, self.context, &path, &value)
        }
    }
}

pub(in crate::document) fn set_component(
    scene: &mut SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
    previous: Option<&Arc<ExpandedScene>>,
    entity: EntityUuid,
    component: &ComponentTypeId,
    record: &SceneComponent,
) -> Result<(), EditorError> {
    let schema = registry.editable(component)?;
    let replacement = known(component, record, schema)?;
    let expanded = projection(scene, prefabs, registry, previous, entity)?;
    let mut destination =
        Destination::resolve(scene, registry, expanded.as_deref(), entity, schema)?;
    if let Storage::Records(_, records) = &mut destination.storage {
        let candidate = destination.context.scope.remap(replacement)?;
        if let Some(current) = records.get(component) {
            validate_change(schema, known(component, current, schema)?, &candidate)?;
        }
        records.insert(
            component.clone(),
            SceneComponent::known(record.version(), candidate.into_owned()),
        );
        return Ok(());
    }
    let target = destination
        .target
        .ok_or(EditorError::MissingEntity(entity))?;
    if let Some(current) = target.components.get(component) {
        let from = known(component, current, schema)?;
        check_read_only_fields(schema, from, replacement)?;
        for field in schema.fields() {
            if let Ok(value) = replacement.get_path(field.path())
                && from.get_path(field.path()).ok() != Some(value)
            {
                if destination.in_variant && !collider::is_collider(component) {
                    destination.write_field(field.path(), value)?;
                } else {
                    destination.store(field.path(), value, None)?;
                }
            }
        }
        return Ok(());
    }
    let Storage::Mount(instance) = destination.storage else {
        return Err(EditorError::InheritedPrefabChild);
    };
    if !destination.child_path.is_empty() {
        return Err(EditorError::InheritedPrefabChild);
    }
    let value = destination.context.scope.remap(replacement)?.into_owned();
    if instance.removed_components.remove(component) {
        // Re-project the restored inherited component before comparing fields.
        return set_component(scene, prefabs, registry, None, entity, component, record);
    }
    instance.added_components.insert(
        component.clone(),
        SceneComponent::known(record.version(), value),
    );
    Ok(())
}

pub(in crate::document) fn remove_component(
    scene: &mut SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
    entity: EntityUuid,
    component: &ComponentTypeId,
) -> Result<(), EditorError> {
    let Some(expanded) = projection(scene, prefabs, registry, None, entity)? else {
        row_mut(scene, entity)?.components.remove(component);
        return Ok(());
    };
    let target = if let Some(variant) = &mut scene.variant {
        let added = variant
            .added_children
            .iter_mut()
            .find(|r| r.id == entity)
            .ok_or(EditorError::InheritedPrefabChild)?;
        if added.prefab.is_none() {
            added.components.remove(component);
            return Ok(());
        }
        added
    } else {
        let origin = expanded
            .provenance
            .get(&entity)
            .ok_or(EditorError::MissingEntity(entity))?;
        if !origin.child_path.is_empty() {
            return Err(EditorError::InheritedPrefabChild);
        }
        row_mut(scene, origin.instance)?
    };
    let mount = target
        .prefab
        .as_mut()
        .ok_or(EditorError::NotPrefabInstance(entity))?;
    if !expanded
        .resolve_target(target.id, &[])
        .is_some_and(|r| r.components.contains_key(component))
    {
        return Ok(());
    }
    if target.components.remove(component).is_none()
        && mount.added_components.remove(component).is_none()
    {
        mount.removed_components.insert(component.clone());
    }
    let mut keep = |address: &String| {
        let remove = expanded
            .parse_override(target.id, address, registry.catalog())
            .is_ok_and(|path| path.child_path().is_empty() && path.component() == component);
        if remove {
            mount.override_baselines.remove(address);
        }
        !remove
    };
    mount.overrides.retain(|addr, _| keep(addr));
    mount.keyed_list_patches.retain(|addr, _| keep(addr));
    Ok(())
}

pub(super) fn set_record_field(
    records: &mut BTreeMap<ComponentTypeId, SceneComponent>,
    schema: &ComponentSchema,
    entity: EntityUuid,
    path: &ComponentFieldPath,
    value: &ComponentValue,
) -> Result<(), EditorError> {
    let component = schema.id();
    let record = records
        .get_mut(component)
        .ok_or_else(|| EditorError::MissingComponent {
            entity,
            component: component.clone(),
        })?;
    let current = known(component, record, schema)?;
    let mut replacement = current.clone();
    replacement.set_path_with_schema(path, value.clone(), schema)?;
    validate_change(schema, current, &replacement)?;
    *record = SceneComponent::known(record.version(), replacement);
    Ok(())
}

fn validate_change(
    schema: &ComponentSchema,
    original: &ComponentValue,
    next: &ComponentValue,
) -> Result<(), EditorError> {
    check_read_only_fields(schema, original, next)?;
    validate_component_value(schema, next)?;
    crate::document::edits::validate_compact_assets(schema, next)
}

fn check_read_only_fields(
    schema: &ComponentSchema,
    original: &ComponentValue,
    next: &ComponentValue,
) -> Result<(), EditorError> {
    for field in schema.fields() {
        if !field.has_capability(ComponentCapability::Edit)
            && original.get_path(field.path()).ok() != next.get_path(field.path()).ok()
        {
            return Err(EditorError::ReadOnlyField(field.path().clone()));
        }
    }
    Ok(())
}

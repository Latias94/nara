use super::*;
#[cfg(feature = "cook")]
pub(super) type FieldBindings = BTreeMap<ComponentFieldPath, TemplateEntityBinding>;

#[cfg(feature = "cook")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateEntityBinding {
    MountFallback(EntityUuid),
    Unresolved(EntityUuid),
}

#[cfg(feature = "cook")]
#[derive(Default)]
pub struct TemplateMountBindings {
    fields: BTreeMap<EntityUuid, BTreeMap<ComponentTypeId, FieldBindings>>,
    pub(super) animation: BTreeSet<EntityUuid>,
    path_bytes: usize,
    pub(in super::super) budget: budget::Budget,
}

#[cfg(feature = "cook")]
impl TemplateMountBindings {
    pub fn entity_fields(
        &self,
        entity: EntityUuid,
    ) -> impl Iterator<
        Item = (
            &ComponentTypeId,
            &BTreeMap<ComponentFieldPath, TemplateEntityBinding>,
        ),
    > {
        self.fields.get(&entity).into_iter().flatten()
    }

    pub fn has_animation_fallback(&self, entity: EntityUuid) -> bool {
        self.animation.contains(&entity)
    }

    pub(super) fn remove_component(&mut self, entity: EntityUuid, id: &ComponentTypeId) {
        if let Some(fields) = self.fields.get_mut(&entity).and_then(|row| row.remove(id)) {
            self.path_bytes -= fields.keys().map(binding_cost).sum::<usize>();
        }
    }

    pub(super) fn component_trace<'a>(
        &'a mut self,
        fields: &'a mut FieldBindings,
    ) -> BindingTrace<'a> {
        BindingTrace {
            fields,
            path_bytes: &mut self.path_bytes,
            budget: &self.budget,
        }
    }
    pub(super) fn replace(
        &mut self,
        entity: EntityUuid,
        id: &ComponentTypeId,
        fields: FieldBindings,
    ) {
        self.remove_component(entity, id);
        if !fields.is_empty() {
            self.fields
                .entry(entity)
                .or_default()
                .insert(id.clone(), fields);
        }
    }
    pub(super) fn trace(
        &mut self,
        entity: EntityUuid,
        component: &ComponentTypeId,
    ) -> BindingTrace<'_> {
        let fields = self
            .fields
            .entry(entity)
            .or_default()
            .entry(component.clone())
            .or_default();
        BindingTrace {
            fields,
            path_bytes: &mut self.path_bytes,
            budget: &self.budget,
        }
    }

    pub(super) fn canonicalize_sets(
        &mut self,
        document: DocumentId,
        entities: &[SceneEntity],
        schemas: &ComponentSchemaCatalog,
    ) -> Result<(), PrefabError> {
        for entity in entities {
            let Some(components) = self.fields.get_mut(&entity.id) else {
                continue;
            };
            for (id, fields) in components
                .iter_mut()
                .filter(|(_, fields)| !fields.is_empty())
            {
                if let Some(schema) = find_schema(schemas, id)
                    && let Some(value) = entity.components.get(id).and_then(SceneComponent::value)
                {
                    self.budget
                        .charge(fields.keys().map(|p| path_storage(p.segments())).sum())?;
                    let reindexed =
                        canonicalize_set_paths(fields, schema, value).map_err(|source| {
                            PrefabError::invalid_document(
                                document,
                                SceneDocumentError::InvalidComponentValue {
                                    entity: entity.id,
                                    component: id.clone(),
                                    source: source.into(),
                                },
                            )
                        })?;
                    let mut trace = BindingTrace {
                        fields,
                        path_bytes: &mut self.path_bytes,
                        budget: &self.budget,
                    };
                    trace.remove_prefix(&[]);
                    for (path, binding) in reindexed {
                        trace.insert(path, binding)?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(feature = "cook")]
pub(super) struct BindingTrace<'a> {
    fields: &'a mut FieldBindings,
    path_bytes: &'a mut usize,
    budget: &'a budget::Budget,
}

#[cfg(feature = "cook")]
impl BindingTrace<'_> {
    fn insert(
        &mut self,
        path: ComponentFieldPath,
        binding: TemplateEntityBinding,
    ) -> Result<(), PrefabError> {
        if let Some(current) = self.fields.get_mut(&path) {
            *current = binding;
            return Ok(());
        }
        let cost = binding_cost(&path);
        if cost > MAX_BINDING_PATH_BYTES - *self.path_bytes {
            return Err(PrefabError::BindingPathByteLimit {
                limit: MAX_BINDING_PATH_BYTES,
            });
        }
        *self.path_bytes += cost;
        self.fields.insert(path, binding);
        Ok(())
    }
    fn retain(&mut self, mut keep: impl FnMut(&ComponentFieldPath, TemplateEntityBinding) -> bool) {
        self.fields.retain(|path, binding| {
            if keep(path, *binding) {
                true
            } else {
                *self.path_bytes -= binding_cost(path);
                false
            }
        });
    }
    pub(super) fn remove_prefix(&mut self, prefix: &[ComponentFieldPathSegment]) {
        self.retain(|p, _| !p.segments().starts_with(prefix));
    }
    pub(super) fn record(
        &mut self,
        segments: &[ComponentFieldPathSegment],
        binding: TemplateEntityBinding,
    ) -> Result<(), PrefabError> {
        self.budget.charge(path_storage(segments))?;
        let path = ComponentFieldPath::new(segments.iter().cloned());
        self.insert(path, binding)?;
        Ok(())
    }
}

#[cfg(feature = "cook")]
fn path_storage(segments: &[ComponentFieldPathSegment]) -> usize {
    96 + std::mem::size_of_val(segments)
        + segments
            .iter()
            .map(|s| match s {
                ComponentFieldPathSegment::Field(name)
                | ComponentFieldPathSegment::Variant(name) => name.len(),
                _ => 0,
            })
            .sum::<usize>()
}
#[cfg(feature = "cook")]
fn binding_cost(path: &ComponentFieldPath) -> usize {
    // Reserve growth to a full decimal u32 when a set is reordered on the wire.
    path.to_string().len()
        + 10 * usize::from(matches!(
            path.segments().last(),
            Some(ComponentFieldPathSegment::Index(_))
        ))
}
#[cfg(feature = "cook")]
fn canonicalize_set_paths(
    fields: &FieldBindings,
    schema: &ComponentSchema,
    value: &ComponentValue,
) -> Result<FieldBindings, ComponentCodecError> {
    let mut set_indices = BTreeMap::new();
    let mut reindexed = FieldBindings::new();
    for (original, &binding) in fields {
        let mut path = original.clone();
        if let Some((ComponentFieldPathSegment::Index(index), parent)) =
            path.segments().split_last()
            && is_entity_set(schema, parent)
        {
            let parent = ComponentFieldPath::new(parent.iter().cloned());
            let indices = match set_indices.entry(parent) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let list = value.get_path(entry.key())?;
                    entry.insert(entity_set_wire_indices(list)?)
                }
            };
            let &wire_index = indices.get(*index as usize).ok_or_else(|| {
                ComponentCodecError::invalid_field(path.to_string(), "an existing set member")
            })?;
            let mut segments = path.into_segments();
            segments.pop();
            segments.push(ComponentFieldPathSegment::index(wire_index));
            path = ComponentFieldPath::new(segments);
        }
        reindexed.insert(path, binding);
    }
    Ok(reindexed)
}

#[cfg(feature = "cook")]
fn entity_set_wire_indices(list: &ComponentValue) -> Result<Vec<u32>, ComponentCodecError> {
    let invalid = || ComponentCodecError::invalid_field("NPRF binding", "a set of entity UUIDs");
    let ComponentValue::List(items) = list else {
        return Err(invalid());
    };
    let mut sorted = items
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let ComponentValue::EntityReference(id) = value else {
                return Err(invalid());
            };
            Ok((*id, index))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Entity sets use UUID ordering in both the native BTreeSet and dynamic Postcard codec.
    sorted.sort_unstable_by_key(|&(uuid, _)| uuid);
    let mut positions = vec![0; sorted.len()];
    for (wire_index, (_, original_index)) in (0..).zip(sorted) {
        positions[original_index] = wire_index;
    }
    Ok(positions)
}

#[cfg(feature = "cook")]
pub(super) fn remap_with_paths(
    value: &mut ComponentValue,
    path: &mut Vec<ComponentFieldPathSegment>,
    remap: &mut impl FnMut(&mut EntityUuid, &[ComponentFieldPathSegment]) -> Result<(), PrefabError>,
) -> Result<(), PrefabError> {
    match value {
        ComponentValue::EntityReference(id) => remap(id, path)?,
        ComponentValue::List(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                path.push(ComponentFieldPathSegment::index(index as u32));
                remap_with_paths(item, path, remap)?;
                path.pop();
            }
        }
        ComponentValue::Map(fields) => {
            for (key, value) in fields {
                path.push(ComponentFieldPathSegment::field(key));
                remap_with_paths(value, path, remap)?;
                path.pop();
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(feature = "cook")]
fn collect_relative_bindings(
    value: &mut ComponentValue,
    scope: &Scope<'_>,
    fallback: Option<&Scope<'_>>,
    path: &mut Vec<ComponentFieldPathSegment>,
    out: &mut Vec<RelativeEntityBinding>,
) -> Result<(), PrefabError> {
    remap_with_paths(value, path, &mut |id, path| {
        if let Some(target) = scope.resolve(*id) {
            *id = target;
            return Ok(());
        }
        scope.budget.charge(path_storage(path))?;
        let binding = if let Some(&target) = fallback.and_then(|s| s.ids.get(id)) {
            let original = *id;
            *id = target;
            TemplateEntityBinding::MountFallback(original)
        } else {
            TemplateEntityBinding::Unresolved(*id)
        };
        out.push((path.to_vec(), binding));
        Ok(())
    })
}

#[cfg(feature = "cook")]
type RelativeEntityBinding = (Vec<ComponentFieldPathSegment>, TemplateEntityBinding);
#[cfg(feature = "cook")]
pub(super) type KeyedInsertBindings = (
    nara_reflect::ComponentPropertyKey,
    Vec<RelativeEntityBinding>,
);
#[cfg(feature = "cook")]
pub(super) type KeyedPatchBindings = (
    nara_reflect::ComponentPropertyKey,
    ComponentFieldPath,
    Vec<RelativeEntityBinding>,
);

#[cfg(feature = "cook")]
#[derive(Default)]
pub(super) struct KeyedBindings {
    inserts: Vec<KeyedInsertBindings>,
    patches: Vec<KeyedPatchBindings>,
}
pub(super) fn remap_keyed_list_patch(
    patch: &mut KeyedListPatch,
    list_shape: &ComponentValueShape,
    enclosing: &Scope<'_>,
    fallback: Option<&Scope<'_>>,
    #[cfg(feature = "cook")] mut trace: Option<&mut KeyedBindings>,
) -> Result<(), PrefabError> {
    #[cfg(feature = "cook")]
    let key_member_name = KeyedListDescriptor::new(list_shape).map(|d| d.key.name.as_str());
    #[cfg(not(feature = "cook"))]
    let _ = list_shape;

    for ins in &mut patch.insert {
        #[cfg(feature = "cook")]
        if let Some(trace) = trace.as_deref_mut() {
            let mut collected = Vec::new();
            let mut path = Vec::new();
            collect_relative_bindings(
                &mut ins.value,
                enclosing,
                fallback,
                &mut path,
                &mut collected,
            )?;
            if !collected.is_empty()
                && let Some(member) = key_member_name
                && let Some(key) = ins
                    .value
                    .get(member)
                    .and_then(|v| nara_reflect::ComponentPropertyKey::from_value(v.into()))
            {
                trace.inserts.push((key, collected));
            }
            continue;
        }
        visit_entity_references_mut(&mut ins.value, |id| {
            if let Some(final_id) = enclosing
                .resolve(*id)
                .or_else(|| fallback.and_then(|scope| scope.ids.get(id).copied()))
            {
                *id = final_id;
            }
        });
    }
    for (item_key, fields) in &mut patch.patch {
        for (rel_path, value) in fields {
            #[cfg(feature = "cook")]
            if let Some(trace) = trace.as_deref_mut() {
                let mut collected = Vec::new();
                let mut path = Vec::new();
                collect_relative_bindings(value, enclosing, fallback, &mut path, &mut collected)?;
                trace
                    .patches
                    .push((item_key.clone(), rel_path.clone(), collected));
                continue;
            }
            let _ = (item_key, rel_path);
            visit_entity_references_mut(value, |id| {
                if let Some(final_id) = enclosing
                    .resolve(*id)
                    .or_else(|| fallback.and_then(|scope| scope.ids.get(id).copied()))
                {
                    *id = final_id;
                }
            });
        }
    }
    Ok(())
}

#[cfg(feature = "cook")]
pub(super) fn record_keyed_list_bindings(
    trace: &mut BindingTrace<'_>,
    list_path: &ComponentFieldPath,
    list_shape: &ComponentValueShape,
    current_list: &ComponentValue,
    patched_list: &ComponentValue,
    trace_entity: EntityUuid,
    bindings: &KeyedBindings,
) -> Result<(), PrefabError> {
    let ComponentValue::List(patched_items) = patched_list else {
        return Ok(());
    };
    let descriptor = KeyedListDescriptor::new(list_shape).expect("validated keyed list");
    let item = descriptor.item;
    let key_of = |v: &ComponentValue| descriptor.key_of(v);
    let base: Vec<_> = list_path
        .segments()
        .iter()
        .map(|segment| match segment {
            ComponentFieldPathSegment::Variant(variant) => {
                ComponentFieldPathSegment::field(variant)
            }
            segment => segment.clone(),
        })
        .collect();

    // 1. Drain any existing bindings under `base` and key-track them against `current_list`.
    let old_keys: Vec<Option<nara_reflect::ComponentPropertyKey>> = match current_list {
        ComponentValue::List(items) => items.iter().map(key_of).collect(),
        _ => Vec::new(),
    };

    let mut surviving_by_key: Vec<(
        &nara_reflect::ComponentPropertyKey,
        Vec<ComponentFieldPathSegment>,
        TemplateEntityBinding,
    )> = Vec::new();
    trace.retain(|old_path, binding| {
        if let Some(after_base) = old_path.segments().strip_prefix(base.as_slice()) {
            if let Some((ComponentFieldPathSegment::Index(old_idx), sub_tail)) =
                after_base.split_first()
                && let Some(Some(old_key)) = old_keys.get(*old_idx as usize)
            {
                surviving_by_key.push((old_key, sub_tail.to_vec(), binding));
            }
            false
        } else {
            true
        }
    });

    // 2. Index surviving/inserted items in `patched_list` by key.
    let new_items_by_key: BTreeMap<nara_reflect::ComponentPropertyKey, (u32, &ComponentValue)> =
        patched_items
            .iter()
            .enumerate()
            .filter_map(|(idx, val)| Some((key_of(val)?, (idx as u32, val))))
            .collect();

    // Replay survivors, inserts, then field patches in value-edit order.
    for (old_key, sub_tail, binding) in surviving_by_key {
        let Some(&(new_idx, _)) = new_items_by_key.get(old_key) else {
            continue;
        };
        let mut full = base.clone();
        full.push(ComponentFieldPathSegment::index(new_idx));
        full.extend(sub_tail);
        trace.record(&full, binding)?;
    }

    // Inserts must be visible to subsequent subtree replacements.
    for (item_key, bindings) in &bindings.inserts {
        let Some(&(idx, _)) = new_items_by_key.get(item_key) else {
            continue;
        };
        for (rel, binding) in bindings {
            let mut full = base.clone();
            full.push(ComponentFieldPathSegment::index(idx));
            full.extend(rel.iter().cloned());
            trace.record(&full, *binding)?;
        }
    }
    for (item_key, rel_field, bindings) in &bindings.patches {
        let Some(&(idx, patched_item)) = new_items_by_key.get(item_key) else {
            continue;
        };
        let resolved = patched_item
            .resolve_path_with_shape(rel_field, item)
            .map_err(|err| override_error(trace_entity, "keyed-list binding", err.into()))?;
        let mut prefix = base.clone();
        prefix.push(ComponentFieldPathSegment::index(idx));
        prefix.extend(resolved.segments().iter().map(|s| match s {
            ComponentFieldPathSegment::Variant(v) => ComponentFieldPathSegment::field(v),
            s => s.clone(),
        }));
        trace.remove_prefix(&prefix);
        for (rel, binding) in bindings {
            let mut full = prefix.clone();
            full.extend_from_slice(rel);
            trace.record(&full, *binding)?;
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "cook"))]
#[test]
fn indexed_paths_refund_exact_cost_on_replace_prefix_and_component_removal() {
    let id = EntityUuid::try_from_uuid(uuid::Uuid::from_u128(1)).unwrap();
    let component = ComponentTypeId::new("test.Bindings");
    let mut bindings = TemplateMountBindings::default();
    for index in [0, 100, 10_000] {
        let path = ComponentFieldPath::new([
            ComponentFieldPathSegment::field("links"),
            ComponentFieldPathSegment::index(index),
        ]);
        let mut trace = bindings.trace(id, &component);
        trace
            .insert(path.clone(), TemplateEntityBinding::Unresolved(id))
            .unwrap();
        trace
            .insert(path.clone(), TemplateEntityBinding::MountFallback(id))
            .unwrap();
        assert_eq!(*trace.path_bytes, path.to_string().len() + 10);
        trace.remove_prefix(&path.segments()[..1]);
        assert_eq!(bindings.path_bytes, 0);
        bindings
            .trace(id, &component)
            .insert(path, TemplateEntityBinding::Unresolved(id))
            .unwrap();
        bindings.remove_component(id, &component);
        assert_eq!(bindings.path_bytes, 0);
    }
}

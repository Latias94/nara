use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::{self, Display, Formatter, Write},
};

use nara_core::EntityUuid;
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathParseError,
    ComponentFieldPathSegment, ComponentFieldSchema, ComponentNumericDomain, ComponentPropertyKey,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValue, ComponentValueKind, ComponentValueShape, InsertAnchor, KeyedListInsert,
    KeyedListPatch, KeyedListPatchError, KeyedListReorder, MAX_KEYED_LIST_PATCH_OPS,
};
use thiserror::Error;

use super::{
    super::{
        CompactValueError, RawKeyedListInsert, RawKeyedListPatch, RawRon, SceneAssetRecord,
        SceneEntity,
        compact::{self, ValueShape},
    },
    MAX_PREFAB_DEPTH,
};

/// A component field on an instance root or one of its generated descendants.
///
/// Ordinary keys use `game.Stats.health` and `child:<uuid>/game.Stats.health`. Nested
/// instances add UUID segments. Use [`Self::canonical_key`] when writing into an override
/// map. It disambiguates component IDs containing dots and quotes field keys when needed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PrefabOverridePath {
    child_path: Vec<EntityUuid>,
    component: ComponentTypeId,
    field: ComponentFieldPath,
}

impl PrefabOverridePath {
    pub fn new(
        child_path: impl IntoIterator<Item = EntityUuid>,
        component: ComponentTypeId,
        field: ComponentFieldPath,
    ) -> Result<Self, PrefabOverrideError> {
        let child_path: Vec<_> = child_path.into_iter().take(MAX_PREFAB_DEPTH + 1).collect();
        if child_path.len() > MAX_PREFAB_DEPTH
            || !field
                .segments()
                .iter()
                .all(ComponentFieldPathSegment::has_valid_variant_name)
        {
            return Err(PrefabOverrideError::InvalidPath);
        }
        Ok(Self {
            child_path,
            component,
            field,
        })
    }

    /// Parse a field path against a schema catalog without a target entity.
    pub fn parse(raw: &str, schemas: &ComponentSchemaCatalog) -> Result<Self, PrefabOverrideError> {
        let (child_path, rest) = split_target(raw)?;
        let component_ids = schemas.components().iter().map(ComponentSchema::id);
        let path = Self::parse_field(child_path, rest, component_ids)?;
        path.value_schema(schemas)?;
        Ok(path)
    }

    #[must_use]
    pub fn child_path(&self) -> &[EntityUuid] {
        &self.child_path
    }

    #[must_use]
    pub fn component(&self) -> &ComponentTypeId {
        &self.component
    }

    #[must_use]
    pub fn field(&self) -> &ComponentFieldPath {
        &self.field
    }

    /// Canonical map key for the current schema catalog. `::` marks the component boundary
    /// if a dot could belong to either a component ID or a field path.
    #[must_use]
    pub fn canonical_key(&self, schemas: &ComponentSchemaCatalog) -> String {
        let mut key = self.to_string();
        if Self::parse(&key, schemas)
            .as_ref()
            .is_ok_and(|path| path == self)
        {
            return key;
        }
        key.clear();
        let _ = self.write_key(&mut key, "::");
        key
    }

    pub(super) fn parse_target(
        child_path: Vec<EntityUuid>,
        rest: &str,
        schemas: &ComponentSchemaCatalog,
        target: &SceneEntity,
    ) -> Result<Self, PrefabOverrideError> {
        match Self::parse_field(child_path, rest, target.components.keys()) {
            Err(PrefabOverrideError::UnknownComponent) => {
                let component_ids = schemas.components().iter().map(ComponentSchema::id);
                let (component, _) = split_component(rest, component_ids)?;
                Err(PrefabOverrideError::MissingComponent(component.clone()))
            }
            result => result,
        }
    }

    fn parse_field<'a>(
        child_path: Vec<EntityUuid>,
        rest: &str,
        component_ids: impl Iterator<Item = &'a ComponentTypeId>,
    ) -> Result<Self, PrefabOverrideError> {
        let (component, tail) = split_component(rest, component_ids)?;
        Self::new(child_path, component.clone(), tail.parse()?)
    }

    fn write_key(&self, output: &mut impl Write, delimiter: &str) -> fmt::Result {
        if !self.child_path.is_empty() {
            output.write_str("child:")?;
            for child in &self.child_path {
                write!(output, "{child}/")?;
            }
        }
        let delimiter = if delimiter == "."
            && matches!(
                self.field.segments().first(),
                Some(ComponentFieldPathSegment::Variant(_))
            ) {
            ""
        } else {
            delimiter
        };
        write!(output, "{}{delimiter}{}", self.component, self.field)
    }

    fn value_schema<'a>(
        &self,
        schemas: &'a ComponentSchemaCatalog,
    ) -> Result<OverrideValueSchema<'a>, PrefabOverrideError> {
        let schema = find_schema(schemas, &self.component)
            .ok_or_else(|| PrefabOverrideError::MissingSchema(self.component.clone()))?;
        let (field, tail) = schema
            .fields()
            .iter()
            .find_map(|field| {
                let tail = self
                    .field
                    .segments()
                    .strip_prefix(field.path().segments())?;
                Some((field, tail))
            })
            .ok_or(PrefabOverrideError::UnknownField)?;
        let shape = nested_shape(field.shape(), tail).ok_or(PrefabOverrideError::UnknownField)?;
        Ok(OverrideValueSchema {
            shape,
            depth: self
                .field
                .segments()
                .len()
                .saturating_sub(usize::from(!field.path().is_empty())),
            choice_field: (tail.is_empty() && !field.choices().is_empty()).then_some(field),
        })
    }

    pub(super) fn decode_replacement(
        &self,
        raw: &RawRon,
        schemas: &ComponentSchemaCatalog,
        assets: &BTreeMap<String, SceneAssetRecord>,
    ) -> Result<ComponentValue, PrefabOverrideError> {
        let mut replacement = decode_override_value(self, raw, schemas, assets)?;
        if let Some(shape) = self.value_shape(schemas)? {
            shape.materialize_defaults(&mut replacement);
        }
        Ok(replacement)
    }

    /// Returns the declared shape of the addressed value, or `None` for a dynamic entry.
    pub fn value_shape<'a>(
        &self,
        schemas: &'a ComponentSchemaCatalog,
    ) -> Result<Option<Cow<'a, ComponentValueShape>>, PrefabOverrideError> {
        Ok(match self.value_schema(schemas)?.shape {
            ValueShape::Declared(shape) => Some(shape),
            ValueShape::Dynamic => None,
        })
    }

    /// Returns the unwrapped `KeyedList` shape, its item shape, and nesting depth for patch codecs.
    pub(super) fn keyed_list_shapes(
        &self,
        schemas: &ComponentSchemaCatalog,
        address: &str,
    ) -> Result<(ComponentValueShape, ComponentValueShape, usize), PrefabOverrideError> {
        let value_schema = self.value_schema(schemas)?;
        let ValueShape::Declared(shape) = value_schema.shape else {
            return Err(PrefabOverrideError::KeyedListPatch(
                address.to_owned(),
                Box::new(KeyedListPatchError::NotKeyedList),
            ));
        };
        let mut current = shape.as_ref();
        while let ComponentValueShape::Optional { value } = current {
            current = value;
        }
        let ComponentValueShape::KeyedList { item, .. } = current else {
            return Err(PrefabOverrideError::KeyedListPatch(
                address.to_owned(),
                Box::new(KeyedListPatchError::NotKeyedList),
            ));
        };
        Ok((current.clone(), item.as_ref().clone(), value_schema.depth))
    }
}

/// Decode one sparse [`RawKeyedListPatch`] using the addressed `KeyedList` schema and aliases.
pub fn decode_keyed_list_patch(
    path: &PrefabOverridePath,
    address: &str,
    raw: &RawKeyedListPatch,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<(ComponentValueShape, KeyedListPatch), PrefabOverrideError> {
    let patch_ops = raw
        .patch
        .values()
        .fold(0usize, |acc, fields| acc.saturating_add(fields.len()));
    let ops = raw
        .remove
        .len()
        .saturating_add(raw.insert.len())
        .saturating_add(raw.reorder.len())
        .saturating_add(patch_ops)
        .max(raw.patch.len());
    if ops > MAX_KEYED_LIST_PATCH_OPS {
        return Err(PrefabOverrideError::KeyedListPatch(
            address.to_owned(),
            Box::new(KeyedListPatchError::OperationLimitExceeded {
                ops,
                limit: MAX_KEYED_LIST_PATCH_OPS,
            }),
        ));
    }
    let (list_shape, item_shape, depth) = path.keyed_list_shapes(schemas, address)?;
    let item_value_shape = ValueShape::Declared(Cow::Borrowed(&item_shape));
    let mut insert = Vec::with_capacity(raw.insert.len());
    for entry in &raw.insert {
        let mut value = compact::decode_value(&entry.value, &item_value_shape, depth + 1, assets)?;
        item_shape.materialize_defaults(&mut value);
        insert.push(KeyedListInsert {
            anchor: entry.anchor.clone(),
            value,
        });
    }
    let mut patch = BTreeMap::new();
    for (target_key, raw_fields) in &raw.patch {
        let mut fields = BTreeMap::new();
        for (raw_field, raw_value) in raw_fields {
            let field_path: ComponentFieldPath = raw_field.parse()?;
            if field_path.is_empty() {
                return Err(PrefabOverrideError::KeyedListPatch(
                    address.to_owned(),
                    Box::new(KeyedListPatchError::EmptyPatchFieldPath {
                        key: target_key.clone(),
                    }),
                ));
            }
            let field_shape = nested_shape(&item_shape, field_path.segments())
                .ok_or(PrefabOverrideError::UnknownField)?;
            let mut value = compact::decode_value(
                raw_value,
                &field_shape,
                depth + 1 + field_path.segments().len(),
                assets,
            )?;
            if let ValueShape::Declared(declared) = &field_shape {
                declared.materialize_defaults(&mut value);
            }
            fields.insert(field_path, value);
        }
        patch.insert(target_key.clone(), fields);
    }
    Ok((
        list_shape,
        KeyedListPatch {
            remove: raw.remove.clone(),
            insert,
            reorder: raw.reorder.clone(),
            patch,
        },
    ))
}

/// Encode one validated [`KeyedListPatch`] into its compact sparse wire form.
pub fn encode_keyed_list_patch(
    path: &PrefabOverridePath,
    address: &str,
    patch: &KeyedListPatch,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<RawKeyedListPatch, PrefabOverrideError> {
    let (_, item_shape, depth) = path.keyed_list_shapes(schemas, address)?;
    let item_value_shape = ValueShape::Declared(Cow::Borrowed(&item_shape));
    let mut insert = Vec::with_capacity(patch.insert.len());
    for entry in &patch.insert {
        let value = compact::encode_value(&entry.value, &item_value_shape, depth + 1, assets)?;
        insert.push(RawKeyedListInsert {
            anchor: entry.anchor.clone(),
            value,
        });
    }
    let mut raw_patch = BTreeMap::new();
    for (target_key, fields) in &patch.patch {
        let mut encoded_fields = BTreeMap::new();
        for (field_path, value) in fields {
            if field_path.is_empty() {
                return Err(PrefabOverrideError::KeyedListPatch(
                    address.to_owned(),
                    Box::new(KeyedListPatchError::EmptyPatchFieldPath {
                        key: target_key.clone(),
                    }),
                ));
            }
            let field_shape = nested_shape(&item_shape, field_path.segments())
                .ok_or(PrefabOverrideError::UnknownField)?;
            let raw_value = compact::encode_value(
                value,
                &field_shape,
                depth + 1 + field_path.segments().len(),
                assets,
            )?;
            encoded_fields.insert(field_path.to_string(), raw_value);
        }
        raw_patch.insert(target_key.clone(), encoded_fields);
    }
    Ok(RawKeyedListPatch {
        remove: patch.remove.clone(),
        insert,
        reorder: patch.reorder.clone(),
        patch: raw_patch,
    })
}

pub(super) fn paths_overlap(left: &ComponentFieldPath, right: &ComponentFieldPath) -> bool {
    left.segments().starts_with(right.segments()) || right.segments().starts_with(left.segments())
}

pub(super) fn resolve_set_path(
    value: &ComponentValue,
    path: &ComponentFieldPath,
    schema: &ComponentSchema,
) -> Result<ComponentFieldPath, ComponentFieldPathError> {
    if !path
        .segments()
        .iter()
        .any(|segment| matches!(segment, ComponentFieldPathSegment::Key(_)))
    {
        return Ok(path.clone());
    }
    if let Some((last @ ComponentFieldPathSegment::Field(_), parent)) = path.segments().split_last()
    {
        let resolved = value
            .resolve_path_with_schema(&ComponentFieldPath::new(parent.iter().cloned()), schema)?;
        let mut segments = resolved.into_segments();
        segments.push(last.clone());
        return Ok(ComponentFieldPath::new(segments));
    }
    value.resolve_path_with_schema(path, schema)
}

/// Composes two sequential [`KeyedListPatch`] deltas (`first` followed by `second`) into a single
/// canonical patch over the same base `KeyedList`.
///
/// When `resulting_list` (the final post-`second` list) is available, any surviving insert/reorder
/// whose previous anchor was removed by `second` is re-anchored cleanly from `resulting_list`.
pub fn compose_keyed_list_patches(
    first: &KeyedListPatch,
    second: &KeyedListPatch,
    list_shape: &ComponentValueShape,
    resulting_list: Option<&ComponentValue>,
) -> Result<KeyedListPatch, KeyedListPatchError> {
    let mut unwrapped = list_shape;
    while let ComponentValueShape::Optional { value } = unwrapped {
        unwrapped = value;
    }
    let ComponentValueShape::KeyedList { item, key } = unwrapped else {
        return Err(KeyedListPatchError::NotKeyedList);
    };
    let ComponentValueShape::Record { members } = item.as_ref() else {
        return Err(KeyedListPatchError::NotKeyedList);
    };
    let key_member = members
        .iter()
        .find(|m| m.id.as_ref() == Some(key))
        .ok_or(KeyedListPatchError::NotKeyedList)?;
    let key_of = |val: &ComponentValue| {
        val.get(&key_member.name)
            .and_then(|v| ComponentPropertyKey::from_value(v.into()))
    };

    let mut merged = first.clone();

    // 1. Apply `second.remove`.
    for rm_key in &second.remove {
        if let Some(pos) = merged
            .insert
            .iter()
            .position(|ins| key_of(&ins.value).as_ref() == Some(rm_key))
        {
            let removed_anchor = merged.insert.remove(pos).anchor;
            merged.reorder.retain(|r| &r.key != rm_key);
            merged.patch.remove(rm_key);
            reanchor_away_from(&mut merged, rm_key, &removed_anchor, &key_of);
        } else {
            let fallback_anchor = merged
                .reorder
                .iter()
                .find(|r| &r.key == rm_key)
                .map(|r| r.anchor.clone());
            merged.remove.insert(rm_key.clone());
            merged.reorder.retain(|r| &r.key != rm_key);
            merged.patch.remove(rm_key);
            if let Some(anchor) = fallback_anchor {
                reanchor_away_from(&mut merged, rm_key, &anchor, &key_of);
            }
        }
    }

    // 2. Apply `second.insert`.
    for ins in &second.insert {
        let Some(ins_key) = key_of(&ins.value) else {
            return Err(KeyedListPatchError::Validation(format!(
                "inserted item is missing declared key member '{}'",
                key_member.name
            )));
        };
        if merged.remove.remove(&ins_key) {
            // Re-inserting a previously removed base key becomes a reorder + full non-key field
            // replacement so `remove` and `insert` never collide on the same key.
            merged.reorder.retain(|r| r.key != ins_key);
            merged.reorder.push(KeyedListReorder {
                key: ins_key.clone(),
                anchor: ins.anchor.clone(),
            });
            let fields = merged.patch.entry(ins_key).or_default();
            fields.clear();
            for member in members {
                if member.name == key_member.name {
                    continue;
                }
                let field_path = ComponentFieldPath::from_fields([member.name.as_str()]);
                if let Some(val) = ins.value.get(&member.name) {
                    fields.insert(field_path, val.clone());
                } else if matches!(member.shape, ComponentValueShape::Optional { .. }) {
                    fields.insert(field_path, ComponentValue::Null);
                }
            }
        } else {
            if merged
                .insert
                .iter()
                .any(|existing| key_of(&existing.value).as_ref() == Some(&ins_key))
            {
                return Err(KeyedListPatchError::InsertKeyAlreadyExists { key: ins_key });
            }
            merged.insert.push(ins.clone());
        }
    }

    // 3. Apply `second.reorder`.
    for re in &second.reorder {
        if merged.remove.contains(&re.key) {
            return Err(KeyedListPatchError::MissingKey {
                key: re.key.clone(),
            });
        }
        merged.reorder.retain(|existing| existing.key != re.key);
        merged.reorder.push(re.clone());
    }

    // 4. Apply `second.patch`.
    for (target_key, fields) in &second.patch {
        if merged.remove.contains(target_key) {
            return Err(KeyedListPatchError::MissingKey {
                key: target_key.clone(),
            });
        }
        if let Some(ins) = merged
            .insert
            .iter_mut()
            .find(|ins| key_of(&ins.value).as_ref() == Some(target_key))
        {
            for (rel_path, replacement) in fields {
                if rel_path.is_empty() {
                    return Err(KeyedListPatchError::EmptyPatchFieldPath {
                        key: target_key.clone(),
                    });
                }
                let resolved = ins
                    .value
                    .resolve_set_path_with_shape(rel_path, item)
                    .map_err(|source| match source {
                        ComponentFieldPathError::CannotMutateKeyMember { member, .. } => {
                            KeyedListPatchError::CannotMutateKeyMember {
                                key: target_key.clone(),
                                member,
                            }
                        }
                        other => KeyedListPatchError::Path {
                            key: target_key.clone(),
                            source: other,
                        },
                    })?;
                ins.value
                    .set_path(&resolved, replacement.clone())
                    .map_err(|source| KeyedListPatchError::Path {
                        key: target_key.clone(),
                        source,
                    })?;
            }
            continue;
        }
        let target_fields = merged.patch.entry(target_key.clone()).or_default();
        for (rel_path, replacement) in fields {
            if rel_path.is_empty() {
                return Err(KeyedListPatchError::EmptyPatchFieldPath {
                    key: target_key.clone(),
                });
            }
            if matches!(
                rel_path.segments().first(),
                Some(ComponentFieldPathSegment::Field(name)) if name == &key_member.name
            ) {
                return Err(KeyedListPatchError::CannotMutateKeyMember {
                    key: target_key.clone(),
                    member: key_member.name.clone(),
                });
            }
            // Fold into an existing ancestor patch if present.
            let ancestor = target_fields.keys().find_map(|existing| {
                let rest = rel_path.segments().strip_prefix(existing.segments())?;
                (!rest.is_empty()).then(|| (existing.clone(), rest.to_vec()))
            });
            if let Some((parent_path, rest)) = ancestor {
                if let Some(parent_val) = target_fields.get_mut(&parent_path) {
                    let rest_path = ComponentFieldPath::new(rest);
                    if let Some(ValueShape::Declared(parent_shape)) =
                        nested_shape(item, parent_path.segments())
                    {
                        let resolved = parent_val
                            .resolve_set_path_with_shape(&rest_path, &parent_shape)
                            .map_err(|source| KeyedListPatchError::Path {
                                key: target_key.clone(),
                                source,
                            })?;
                        parent_val
                            .set_path(&resolved, replacement.clone())
                            .map_err(|source| KeyedListPatchError::Path {
                                key: target_key.clone(),
                                source,
                            })?;
                    } else {
                        parent_val
                            .set_path(&rest_path, replacement.clone())
                            .map_err(|source| KeyedListPatchError::Path {
                                key: target_key.clone(),
                                source,
                            })?;
                    }
                }
                continue;
            }
            // Remove any strict descendants shadowed by this wider path.
            let descendants: Vec<ComponentFieldPath> = target_fields
                .keys()
                .filter(|existing| existing.segments().starts_with(rel_path.segments()))
                .cloned()
                .collect();
            for desc in descendants {
                target_fields.remove(&desc);
            }
            target_fields.insert(rel_path.clone(), replacement.clone());
        }
    }

    // Re-anchor any surviving insert/reorder pointing to a removed key using `resulting_list`.
    if let Some(ComponentValue::List(final_items)) = resulting_list {
        let final_keys: Vec<ComponentPropertyKey> =
            final_items.iter().filter_map(&key_of).collect();
        let inserted_set: std::collections::BTreeSet<ComponentPropertyKey> = merged
            .insert
            .iter()
            .filter_map(|i| key_of(&i.value))
            .collect();
        let mut seen_inserts = std::collections::BTreeSet::new();
        for ins in &mut merged.insert {
            let Some(ins_key) = key_of(&ins.value) else {
                continue;
            };
            let dead_anchor = match &ins.anchor {
                InsertAnchor::Before(a) | InsertAnchor::After(a) => {
                    merged.remove.contains(a) || !final_keys.contains(a)
                }
                InsertAnchor::Start | InsertAnchor::End => false,
            };
            if dead_anchor && let Some(pos) = final_keys.iter().position(|k| k == &ins_key) {
                let prev = final_keys[..pos]
                    .iter()
                    .rev()
                    .find(|k| !inserted_set.contains(*k) || seen_inserts.contains(*k));
                ins.anchor = prev
                    .cloned()
                    .map_or(InsertAnchor::Start, InsertAnchor::After);
            }
            seen_inserts.insert(ins_key);
        }
        for re in &mut merged.reorder {
            let dead_anchor = match &re.anchor {
                InsertAnchor::Before(a) | InsertAnchor::After(a) => {
                    merged.remove.contains(a) || !final_keys.contains(a) || a == &re.key
                }
                InsertAnchor::Start | InsertAnchor::End => false,
            };
            if dead_anchor && let Some(pos) = final_keys.iter().position(|k| k == &re.key) {
                re.anchor = if pos == 0 {
                    InsertAnchor::Start
                } else {
                    InsertAnchor::After(final_keys[pos - 1].clone())
                };
            }
        }
    }

    let ops = merged.op_count();
    if ops > MAX_KEYED_LIST_PATCH_OPS {
        return Err(KeyedListPatchError::OperationLimitExceeded {
            ops,
            limit: MAX_KEYED_LIST_PATCH_OPS,
        });
    }
    Ok(merged)
}

fn reanchor_away_from(
    patch: &mut KeyedListPatch,
    removed_key: &ComponentPropertyKey,
    replacement: &InsertAnchor,
    key_of: &impl Fn(&ComponentValue) -> Option<ComponentPropertyKey>,
) {
    let rewrite = |anchor: &mut InsertAnchor, own_key: Option<&ComponentPropertyKey>| {
        let targets_removed = matches!(
            anchor,
            InsertAnchor::Before(a) | InsertAnchor::After(a) if a == removed_key
        );
        if targets_removed {
            let self_ref = matches!(
                replacement,
                InsertAnchor::Before(a) | InsertAnchor::After(a) if own_key == Some(a)
            );
            *anchor = if self_ref {
                InsertAnchor::End
            } else {
                replacement.clone()
            };
        }
    };
    for ins in &mut patch.insert {
        let own = key_of(&ins.value);
        rewrite(&mut ins.anchor, own.as_ref());
    }
    for re in &mut patch.reorder {
        rewrite(&mut re.anchor, Some(&re.key));
    }
}

pub(super) fn format_child_address(child_path: &[EntityUuid], tail: &str) -> String {
    if child_path.is_empty() {
        return tail.to_owned();
    }
    let mut out = String::from("child:");
    for child in child_path {
        let _ = write!(out, "{child}/");
    }
    out.push_str(tail);
    out
}

struct OverrideValueSchema<'a> {
    shape: ValueShape<'a>,
    depth: usize,
    choice_field: Option<&'a ComponentFieldSchema>,
}

impl OverrideValueSchema<'_> {
    fn validate_choices(&self, value: &ComponentValue) -> Result<(), CompactValueError> {
        if let Some(field) = self.choice_field {
            field.validate_value(value)?;
        }
        Ok(())
    }
}

impl Display for PrefabOverridePath {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        self.write_key(formatter, ".")
    }
}

/// Encode one validated field value into its compact override representation.
pub fn encode_override_value(
    path: &PrefabOverridePath,
    value: &ComponentValue,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<RawRon, PrefabOverrideError> {
    let schema = path.value_schema(schemas)?;
    schema.validate_choices(value)?;
    Ok(compact::encode_value(
        value,
        &schema.shape,
        schema.depth,
        assets,
    )?)
}

/// Decode one override using the addressed field schema and the declaring document's aliases.
pub fn decode_override_value(
    path: &PrefabOverridePath,
    value: &RawRon,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<ComponentValue, PrefabOverrideError> {
    let schema = path.value_schema(schemas)?;
    let value = compact::decode_value(value, &schema.shape, schema.depth, assets)?;
    schema.validate_choices(&value)?;
    Ok(value)
}

#[derive(Debug, Error)]
pub enum PrefabOverrideError {
    #[error("invalid field or child path")]
    InvalidPath,
    #[error("no component ID matches the override path")]
    UnknownComponent,
    #[error("ambiguous component ID, use 'component::field' to mark the boundary")]
    AmbiguousComponent,
    #[error("field is not declared by the component schema")]
    UnknownField,
    #[error("child path does not select an entity in this instance")]
    MissingTarget,
    #[error("target does not have component '{0}'")]
    MissingComponent(ComponentTypeId),
    #[error("schema unavailable for component '{0}'")]
    MissingSchema(ComponentTypeId),
    #[error("component '{0}' is opaque")]
    OpaqueComponent(ComponentTypeId),
    #[error("component schema version {} does not match current version {}", .stored.get(), .current.get())]
    VersionMismatch {
        stored: ComponentSchemaVersion,
        current: ComponentSchemaVersion,
    },
    #[error("field overlaps another override at '{0}'")]
    OverlappingField(String),
    #[error("keyed list patch at '{patch}' overlaps override at '{override_address}'")]
    OverlappingKeyedListPatch {
        patch: String,
        override_address: String,
    },
    #[error("keyed list patch '{0}' failed: {1}")]
    KeyedListPatch(String, #[source] Box<KeyedListPatchError>),
    #[error(transparent)]
    FieldSyntax(#[from] ComponentFieldPathParseError),
    #[error(transparent)]
    Value(#[from] CompactValueError),
    #[error(transparent)]
    FieldPath(#[from] ComponentFieldPathError),
    #[error(transparent)]
    ComponentValue(#[from] ComponentCodecError),
}

pub(super) fn find_schema<'a>(
    schemas: &'a ComponentSchemaCatalog,
    component: &ComponentTypeId,
) -> Option<&'a ComponentSchema> {
    let schemas = schemas.components();
    let index = schemas
        .binary_search_by(|schema| schema.id().cmp(component))
        .ok()?;
    schemas.get(index)
}

pub(super) fn split_target(raw: &str) -> Result<(Vec<EntityUuid>, &str), PrefabOverrideError> {
    let Some(mut rest) = raw.strip_prefix("child:") else {
        return Ok((Vec::new(), raw));
    };
    let mut children = Vec::new();
    while let Some((segment, tail)) = rest.split_once('/') {
        let Ok(child) = segment.parse::<EntityUuid>() else {
            break;
        };
        if children.len() == MAX_PREFAB_DEPTH {
            return Err(PrefabOverrideError::InvalidPath);
        }
        children.push(child);
        rest = tail;
    }
    if children.is_empty() || rest.is_empty() {
        return Err(PrefabOverrideError::InvalidPath);
    }
    Ok((children, rest))
}

fn split_component<'a, 'ids>(
    text: &'a str,
    component_ids: impl Iterator<Item = &'ids ComponentTypeId>,
) -> Result<(&'ids ComponentTypeId, &'a str), PrefabOverrideError> {
    if let Some((explicit, tail)) = text
        .split_once("::")
        .filter(|(explicit, _)| ComponentTypeId::try_new(*explicit).is_ok())
    {
        return component_ids
            .filter(|id| id.as_str() == explicit)
            .map(|id| (id, tail))
            .next()
            .ok_or(PrefabOverrideError::UnknownComponent);
    }
    let mut found = None;
    for id in component_ids {
        if let Some(tail) = text.strip_prefix(id.as_str()).and_then(|tail| {
            tail.strip_prefix('.')
                .or_else(|| tail.starts_with('#').then_some(tail))
        }) {
            if found.is_some_and(|(other, _)| other != id) {
                return Err(PrefabOverrideError::AmbiguousComponent);
            }
            found = Some((id, tail));
        }
    }
    found.ok_or(PrefabOverrideError::UnknownComponent)
}

pub(super) fn nested_shape<'a>(
    shape: &'a ComponentValueShape,
    tail: &[ComponentFieldPathSegment],
) -> Option<ValueShape<'a>> {
    shape_at_path(shape, tail, false)
}

#[cfg(feature = "cook")]
pub(super) fn is_entity_set(schema: &ComponentSchema, path: &[ComponentFieldPathSegment]) -> bool {
    let Some(ValueShape::Declared(shape)) = schema.fields().iter().find_map(|field| {
        let tail = path.strip_prefix(field.path().segments())?;
        shape_at_path(field.shape(), tail, true)
    }) else {
        return false;
    };
    let mut shape = shape.as_ref();
    while let ComponentValueShape::Optional { value } = shape {
        shape = value;
    }
    matches!(shape, ComponentValueShape::Set { item } if matches!(**item, ComponentValueShape::EntityRef))
}

fn shape_at_path<'a>(
    mut shape: &'a ComponentValueShape,
    tail: &[ComponentFieldPathSegment],
    concrete: bool,
) -> Option<ValueShape<'a>> {
    for (index, segment) in tail.iter().enumerate() {
        while let ComponentValueShape::Optional { value } = shape {
            shape = value;
        }
        shape = match (shape, segment) {
            (ComponentValueShape::Record { members }, ComponentFieldPathSegment::Field(name)) => {
                &members.iter().find(|member| &member.name == name)?.shape
            }
            (ComponentValueShape::Map { value }, ComponentFieldPathSegment::Field(_)) => value,
            (ComponentValueShape::Enum { variants }, segment) => {
                let name = match segment {
                    ComponentFieldPathSegment::Variant(name) => name,
                    ComponentFieldPathSegment::Field(name) if concrete => name,
                    _ => return None,
                };
                match variants
                    .iter()
                    .find(|variant| variant.name == *name)?
                    .payload
                    .as_ref()
                {
                    Some(payload) => payload,
                    None if index + 1 == tail.len() => {
                        return Some(ValueShape::Declared(Cow::Owned(
                            ComponentValueShape::scalar(ComponentValueKind::Null),
                        )));
                    }
                    None => return None,
                }
            }
            (ComponentValueShape::DynamicMap { .. }, ComponentFieldPathSegment::Field(_)) => {
                shape.path_kind(&tail[index..]).ok()?;
                return Some(ValueShape::Dynamic);
            }
            (ComponentValueShape::List { item }, ComponentFieldPathSegment::Index(_))
            | (
                ComponentValueShape::KeyedList { item, .. },
                ComponentFieldPathSegment::Index(_) | ComponentFieldPathSegment::Key(_),
            ) => item,
            (ComponentValueShape::Scalar { kind, .. }, ComponentFieldPathSegment::Index(_))
                if index + 1 == tail.len() =>
            {
                let domain = match kind {
                    ComponentValueKind::PackedU16 => ComponentNumericDomain::U16,
                    ComponentValueKind::PackedU32 => ComponentNumericDomain::U32,
                    ComponentValueKind::PackedI32 => ComponentNumericDomain::I32,
                    ComponentValueKind::PackedF32 => ComponentNumericDomain::F32,
                    ComponentValueKind::Bytes => ComponentNumericDomain::U8,
                    _ => return None,
                };
                return Some(ValueShape::Declared(Cow::Owned(
                    ComponentValueShape::scalar(domain.value_kind()).with_numeric_domain(domain),
                )));
            }
            _ => return None,
        };
    }
    Some(ValueShape::Declared(Cow::Borrowed(shape)))
}

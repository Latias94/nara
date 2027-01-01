//! Schema-aware path resolution and keyed list indexes.

use super::ComponentValue;
use super::ops::packed_index;
use crate::path::{
    ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentVariantMismatch,
};
use crate::schema::{
    ComponentPropertyKey, ComponentSchema, ComponentValueShape, keyed_list_member,
};
use std::collections::HashMap;

impl ComponentValue {
    /// Resolves any [`ComponentFieldPathSegment::Key`] segments in `path` against `schema` into
    /// their current concrete list indices, returning an index-resolved path usable with
    /// [`Self::get_path`], [`Self::read_path`], or [`Self::set_path`].
    pub fn resolve_path_with_schema(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        self.resolve_path_with_schema_inner(path, schema, Resolution::Read)
    }

    /// Resolves any [`ComponentFieldPathSegment::Key`] segments in `path` against a known root
    /// `shape` (for nested sub-values such as a `KeyedList` or `Record`).
    pub fn resolve_path_with_shape(
        &self,
        path: &ComponentFieldPath,
        shape: &ComponentValueShape,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        self.resolve_segments_with_shape(path.segments(), 0, Some(shape), Resolution::Read, None)
            .map(|(path, _)| path)
    }

    /// Resolves a mutation path against a known root `shape`, allowing missing leaf map/optional
    /// fields while forbidding mutations to any declared `KeyedList` key member along the path.
    pub fn resolve_set_path_with_shape(
        &self,
        path: &ComponentFieldPath,
        shape: &ComponentValueShape,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        self.resolve_segments_with_shape(path.segments(), 0, Some(shape), Resolution::Set, None)
            .map(|(path, _)| path)
    }

    /// Canonicalizes any `Index` segments targeting a declared `KeyedList` in `schema` into
    /// stable [`ComponentFieldPathSegment::Key`] segments so overrides and editor writes track
    /// element identity across reorders and insertions.
    pub fn canonicalize_path_with_schema(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        self.resolve_path_with_schema_inner(path, schema, Resolution::Canonical)
    }

    pub fn get_path_with_schema(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<&ComponentValue, ComponentFieldPathError> {
        let resolved = self.resolve_path_with_schema(path, schema)?;
        self.get_path(&resolved)
    }

    pub fn get_path_mut_with_schema(
        &mut self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<&mut ComponentValue, ComponentFieldPathError> {
        let resolved = self.resolve_replace_path(path, schema)?;
        self.get_path_mut(&resolved)
    }

    pub fn read_path_with_schema(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<Self, ComponentFieldPathError> {
        let resolved = self.resolve_path_with_schema(path, schema)?;
        self.read_path(&resolved)
    }

    pub fn set_path_with_schema(
        &mut self,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &ComponentSchema,
    ) -> Result<Option<ComponentValue>, ComponentFieldPathError> {
        let resolved = self.resolve_path_with_schema_inner(path, schema, Resolution::Set)?;
        self.set_path(&resolved, value)
    }

    pub fn replace_path_with_schema(
        &mut self,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &ComponentSchema,
    ) -> Result<ComponentValue, ComponentFieldPathError> {
        let resolved = self.resolve_replace_path(path, schema)?;
        self.replace_path(&resolved, value)
    }

    pub fn remove_path_with_schema(
        &mut self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<ComponentValue, ComponentFieldPathError> {
        let resolved = self.resolve_replace_path(path, schema)?;
        self.remove_path(&resolved)
    }

    pub(crate) fn resolve_replace_path(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        self.resolve_path_with_schema_inner(path, schema, Resolution::Replace)
    }

    pub(crate) fn resolve_field_write(
        &self,
        path: &ComponentFieldPath,
        shape: &ComponentValueShape,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        self.resolve_segments_with_shape(path.segments(), 0, Some(shape), Resolution::Replace, None)
            .map(|(path, _)| path)
    }

    fn resolve_path_with_schema_inner(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
        mode: Resolution,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        let segments = path.segments();
        if segments.is_empty() {
            return Ok(ComponentFieldPath::empty());
        }
        let (prefix_len, shape) = match_schema_field_prefix(segments, schema);
        let prefix = &segments[..prefix_len];
        if mode == Resolution::Set
            && prefix_len == segments.len()
            && matches!(segments.last(), Some(ComponentFieldPathSegment::Field(_)))
        {
            // Verify parent container exists without requiring leaf key to exist yet.
            let parent = self.get_path_segments(&segments[..prefix_len - 1])?;
            if !matches!(parent, ComponentValue::Map(_)) {
                return Err(ComponentFieldPathError::ExpectedMap {
                    path: ComponentFieldPath::new(segments[..prefix_len - 1].iter().cloned()),
                });
            }
            return Ok(path.clone());
        }
        let current = self.get_path_segments(prefix)?;
        current
            .resolve_segments_with_shape(segments, prefix_len, shape, mode, None)
            .map(|(path, _)| path)
    }

    fn resolve_segments_with_shape<'a>(
        &self,
        segments: &[ComponentFieldPathSegment],
        prefix_len: usize,
        root_shape: Option<&'a ComponentValueShape>,
        mode: Resolution,
        mut indexes: Option<&mut NestedIndexes>,
    ) -> Result<(ComponentFieldPath, Option<&'a ComponentValueShape>), ComponentFieldPathError>
    {
        let mut current = self;
        let mut current_shape = root_shape;
        let mut out = segments[..prefix_len].to_vec();
        let forbid_key_member_mutation = matches!(mode, Resolution::Replace | Resolution::Set);
        let mut forbidden_key_member: Option<&str> = None;
        for (depth, segment) in segments.iter().enumerate().skip(prefix_len) {
            let is_last = depth + 1 == segments.len();
            let parent_path = || ComponentFieldPath::new(segments[..depth].iter().cloned());
            let child_path = || ComponentFieldPath::new(segments[..=depth].iter().cloned());
            current_shape = unwrap_optional_shape(current_shape);
            if let Some(member) = forbidden_key_member.take()
                && matches!(
                    segment,
                    ComponentFieldPathSegment::Field(name) | ComponentFieldPathSegment::Variant(name)
                        if name == member
                )
            {
                return Err(ComponentFieldPathError::CannotMutateKeyMember {
                    path: child_path(),
                    member: member.into(),
                });
            }
            match segment {
                ComponentFieldPathSegment::Field(field) => {
                    let ComponentValue::Map(fields) = current else {
                        return Err(ComponentFieldPathError::ExpectedMap {
                            path: parent_path(),
                        });
                    };
                    // An enum's external tag is not a record field. A field alias would
                    // lose the payload shape and any nested key restrictions.
                    if matches!(current_shape, Some(ComponentValueShape::Enum { .. })) {
                        return Err(ComponentFieldPathError::ExpectedMap {
                            path: parent_path(),
                        });
                    }
                    if let Some(next) = fields.get(field) {
                        current = next;
                        current_shape = step_field_shape(current_shape, field);
                        out.push(segment.clone());
                    } else if is_last && mode == Resolution::Set {
                        current_shape = step_field_shape(current_shape, field);
                        out.push(segment.clone());
                        break;
                    } else {
                        return Err(ComponentFieldPathError::MissingField {
                            path: child_path(),
                            field: field.clone(),
                        });
                    }
                }
                ComponentFieldPathSegment::Variant(expected) => {
                    if current_shape.is_some_and(|s| !matches!(s, ComponentValueShape::Enum { .. }))
                    {
                        return Err(ComponentFieldPathError::VariantMismatch(Box::new(
                            ComponentVariantMismatch {
                                path: child_path(),
                                expected: expected.clone(),
                                actual: None,
                            },
                        )));
                    }
                    current = current.variant_payload(expected, child_path)?;
                    current_shape = step_variant_shape(current_shape, expected);
                    out.push(segment.clone());
                }
                ComponentFieldPathSegment::Index(index) => {
                    if is_last && let Some(len) = current.packed_len() {
                        packed_index(&child_path(), *index, len)?;
                        current_shape = None;
                        out.push(segment.clone());
                        break;
                    }
                    let ComponentValue::List(items) = current else {
                        return Err(ComponentFieldPathError::ExpectedList {
                            path: parent_path(),
                        });
                    };
                    let item_index = usize::try_from(*index).unwrap_or(usize::MAX);
                    current = items.get(item_index).ok_or_else(|| {
                        ComponentFieldPathError::IndexOutOfBounds {
                            path: child_path(),
                            index: *index,
                            len: items.len(),
                        }
                    })?;
                    let mut resolved = segment.clone();
                    if let Some(ComponentValueShape::KeyedList { item, key }) = current_shape
                        && let Ok(member) = keyed_list_member(item, key)
                    {
                        if forbid_key_member_mutation {
                            forbidden_key_member = Some(&member.name);
                        }
                        if mode == Resolution::Canonical
                            && let Some(key) = current
                                .get(&member.name)
                                .and_then(|v| ComponentPropertyKey::from_value(v.into()))
                        {
                            resolved = ComponentFieldPathSegment::Key(key);
                        }
                    }
                    current_shape = step_list_shape(current_shape);
                    out.push(resolved);
                }
                ComponentFieldPathSegment::Key(target_key) => {
                    let Some(ComponentValueShape::KeyedList { item, key }) = current_shape else {
                        return Err(ComponentFieldPathError::KeyRequiresSchema {
                            path: child_path(),
                        });
                    };
                    let member = keyed_list_member(item, key).map_err(|_| {
                        ComponentFieldPathError::KeyRequiresSchema { path: child_path() }
                    })?;
                    let ComponentValue::List(items) = current else {
                        return Err(ComponentFieldPathError::ExpectedList {
                            path: parent_path(),
                        });
                    };
                    let idx = match indexes.as_deref_mut() {
                        Some(cache) => cache.lookup(&out, items, &member.name, target_key),
                        None => find_keyed_item_index(items, &member.name, target_key),
                    }
                    .ok_or_else(|| ComponentFieldPathError::KeyNotFound {
                        path: child_path(),
                        key: target_key.clone(),
                    })?;
                    let index = u32::try_from(idx).map_err(|_| {
                        ComponentFieldPathError::IndexOutOfBounds {
                            path: child_path(),
                            index: u32::MAX,
                            len: items.len(),
                        }
                    })?;
                    if forbid_key_member_mutation {
                        forbidden_key_member = Some(member.name.as_str());
                    }
                    current = &items[idx];
                    current_shape = Some(item.as_ref());
                    out.push(if mode == Resolution::Canonical {
                        segment.clone()
                    } else {
                        ComponentFieldPathSegment::Index(index)
                    });
                }
            }
        }
        Ok((ComponentFieldPath::new(out), current_shape))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolution {
    Read,
    Canonical,
    Replace,
    Set,
}

fn match_schema_field_prefix<'a>(
    segments: &[ComponentFieldPathSegment],
    schema: &'a ComponentSchema,
) -> (usize, Option<&'a ComponentValueShape>) {
    let mut best: Option<(usize, &'a ComponentValueShape)> = None;
    for field in schema.fields() {
        let prefix = field.path().segments();
        if prefix.len() <= segments.len()
            && segments[..prefix.len()] == *prefix
            && best.is_none_or(|(len, _)| prefix.len() >= len)
        {
            best = Some((prefix.len(), field.shape()));
        }
    }
    best.map_or((0, None), |(len, shape)| (len, Some(shape)))
}

fn unwrap_optional_shape(mut shape: Option<&ComponentValueShape>) -> Option<&ComponentValueShape> {
    while let Some(ComponentValueShape::Optional { value }) = shape {
        shape = Some(value.as_ref());
    }
    shape
}

fn step_field_shape<'a>(
    shape: Option<&'a ComponentValueShape>,
    field: &str,
) -> Option<&'a ComponentValueShape> {
    match shape? {
        ComponentValueShape::Record { members } => members
            .iter()
            .find(|member| member.name == field)
            .map(|member| &member.shape),
        ComponentValueShape::Map { value } => Some(value.as_ref()),
        _ => None,
    }
}

fn step_variant_shape<'a>(
    shape: Option<&'a ComponentValueShape>,
    expected: &str,
) -> Option<&'a ComponentValueShape> {
    match shape? {
        ComponentValueShape::Enum { variants } => variants
            .iter()
            .find(|variant| variant.name == expected)
            .and_then(|variant| variant.payload.as_ref()),
        _ => None,
    }
}

fn step_list_shape(shape: Option<&ComponentValueShape>) -> Option<&ComponentValueShape> {
    match shape? {
        ComponentValueShape::List { item }
        | ComponentValueShape::KeyedList { item, .. }
        | ComponentValueShape::Set { item } => Some(item.as_ref()),
        _ => None,
    }
}

/// Per-target indexes keyed by resolved locations, so numeric and keyed aliases
/// share a cache. Only prefixes leading to accessed lists allocate nodes.
#[derive(Default)]
pub(crate) struct NestedIndexes {
    #[cfg(test)]
    builds: usize,
    keys: Option<HashMap<ComponentPropertyKey, usize>>,
    children: HashMap<ComponentFieldPathSegment, Self>,
}

impl NestedIndexes {
    #[cfg(test)]
    pub(crate) fn builds(&self) -> usize {
        self.builds + self.children.values().map(Self::builds).sum::<usize>()
    }

    fn lookup(
        &mut self,
        prefix: &[ComponentFieldPathSegment],
        items: &[ComponentValue],
        member: &str,
        key: &ComponentPropertyKey,
    ) -> Option<usize> {
        let mut node = self;
        for segment in prefix {
            node = node.children.entry(segment.clone()).or_default();
        }
        node.keys
            .get_or_insert_with(|| {
                #[cfg(test)]
                {
                    node.builds += 1;
                }
                let mut keys = HashMap::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    if let Some(key) = item
                        .get(member)
                        .and_then(|v| ComponentPropertyKey::from_value(v.into()))
                    {
                        // Preserve first-match resolution until final validation rejects duplicates.
                        keys.entry(key).or_insert(i);
                    }
                }
                keys
            })
            .get(key)
            .copied()
    }

    pub(crate) fn resolve_write<'a>(
        &mut self,
        target: &ComponentValue,
        path: &ComponentFieldPath,
        shape: &'a ComponentValueShape,
    ) -> Result<(ComponentFieldPath, Option<&'a ComponentValueShape>), ComponentFieldPathError>
    {
        let (resolved, leaf) = target.resolve_segments_with_shape(
            path.segments(),
            0,
            Some(shape),
            Resolution::Set,
            Some(self),
        )?;
        self.invalidate(resolved.segments());
        Ok((resolved, leaf))
    }

    fn invalidate(&mut self, path: &[ComponentFieldPathSegment]) {
        let Some((leaf, prefix)) = path.split_last() else {
            *self = Self::default();
            return;
        };
        let mut node = self;
        for segment in prefix {
            let Some(next) = node.children.get_mut(segment) else {
                return;
            };
            node = next;
        }
        node.children.remove(leaf);
        if matches!(
            leaf,
            ComponentFieldPathSegment::Index(_) | ComponentFieldPathSegment::Key(_)
        ) {
            // Replacing a whole item can also change its identity in the parent list.
            node.keys = None;
        }
    }
}

fn find_keyed_item_index(
    items: &[ComponentValue],
    key_member_name: &str,
    target_key: &ComponentPropertyKey,
) -> Option<usize> {
    items.iter().position(|item| {
        item.get(key_member_name)
            .and_then(|value| ComponentPropertyKey::from_value(value.into()))
            .as_ref()
            == Some(target_key)
    })
}

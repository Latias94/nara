use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    error::Error,
    fmt::{self, Display, Formatter},
};

use crate::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathSegment, ComponentValue,
    ComponentValueRef,
};

use super::{
    ComponentFieldId, ComponentFieldSchema, ComponentMemberPathSegment, ComponentPropertyKey,
    ComponentSchema, ComponentShapeError, ComponentShapeErrorKind, ComponentShapeMember,
    ComponentValueKind, ComponentValueShape, GeometryRecord, MAX_SHAPE_BYTES, SetItemKey,
    ShapeBudget, keyed_list_member, validate_bitmask_registry_name, validate_mask,
};

pub(super) const MAX_SHAPE_DEPTH: usize = 40;
const MAX_SHAPE_NODES: usize = 16_384;

pub(crate) fn valid_string_choices(shape: &ComponentValueShape, choices: &[String]) -> bool {
    if choices.is_empty() {
        return true;
    }
    let shape = if let ComponentValueShape::Optional { value } = shape {
        value.as_ref()
    } else {
        shape
    };
    let mut seen = BTreeSet::new();
    matches!(
        shape,
        ComponentValueShape::Scalar {
            kind: ComponentValueKind::String,
            ..
        }
    ) && choices
        .iter()
        .all(|c| !c.trim().is_empty() && seen.insert(c))
}

fn push_index(
    path: &mut Vec<ComponentFieldPathSegment>,
    index: usize,
) -> Result<(), ComponentShapeError> {
    let index =
        u32::try_from(index).map_err(|_| shape_error(path, ComponentShapeErrorKind::NodeLimit))?;
    path.push(ComponentFieldPathSegment::index(index));
    Ok(())
}

impl ComponentPropertyKey {
    #[must_use]
    pub fn from_value(value: ComponentValueRef<'_>) -> Option<Self> {
        match value.kind() {
            ComponentValueKind::String => value.as_str().map(|value| Self::String(value.into())),
            ComponentValueKind::I64 => value.as_i64().map(Self::I64),
            ComponentValueKind::U64 => value.as_u64().map(Self::U64),
            _ => None,
        }
    }

    #[must_use]
    pub fn to_value(&self) -> ComponentValue {
        match self {
            Self::String(value) => ComponentValue::String(value.clone()),
            Self::I64(value) => ComponentValue::I64(*value),
            Self::U64(value) => ComponentValue::U64(*value),
        }
    }

    #[must_use]
    pub const fn value_kind(&self) -> ComponentValueKind {
        match self {
            Self::String(_) => ComponentValueKind::String,
            Self::I64(_) => ComponentValueKind::I64,
            Self::U64(_) => ComponentValueKind::U64,
        }
    }
}

impl Display for ComponentShapeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "component shape at '{}': {:?}",
            self.path, self.kind
        )
    }
}

impl Error for ComponentShapeError {}

impl ShapeBudget {
    pub(crate) fn check_depth(depth: usize) -> Result<(), ComponentShapeErrorKind> {
        if depth > MAX_SHAPE_DEPTH {
            Err(ComponentShapeErrorKind::DepthLimit)
        } else {
            Ok(())
        }
    }

    #[cfg(any(feature = "serde", feature = "postcard"))]
    pub(crate) fn account_scalar_slot(
        &mut self,
        payload: usize,
    ) -> Result<(), ComponentShapeErrorKind> {
        // Replace the provisional scalar node and payload charge with its inline list slot.
        self.add_bytes(size_of::<ComponentValue>() - payload)?;
        self.nodes -= 1;
        Ok(())
    }

    pub(crate) fn check_nodes(&self, count: usize) -> Result<(), ComponentShapeErrorKind> {
        if count > MAX_SHAPE_NODES - self.nodes {
            Err(ComponentShapeErrorKind::NodeLimit)
        } else {
            Ok(())
        }
    }

    pub(crate) fn check_bytes(&self, bytes: usize) -> Result<(), ComponentShapeErrorKind> {
        if self.bytes.saturating_add(bytes) > MAX_SHAPE_BYTES {
            Err(ComponentShapeErrorKind::ByteLimit)
        } else {
            Ok(())
        }
    }

    pub(crate) fn add_bytes(&mut self, bytes: usize) -> Result<(), ComponentShapeErrorKind> {
        self.check_bytes(bytes)?;
        self.bytes += bytes;
        Ok(())
    }

    pub(crate) fn add_node(
        &mut self,
        depth: usize,
        bytes: usize,
    ) -> Result<(), ComponentShapeErrorKind> {
        Self::check_depth(depth)?;
        self.charge_node(bytes)
    }

    pub(crate) fn charge_node(&mut self, bytes: usize) -> Result<(), ComponentShapeErrorKind> {
        self.check_nodes(1)?;
        self.add_bytes(bytes)?;
        self.nodes += 1;
        Ok(())
    }

    fn observe(
        &mut self,
        depth: usize,
        bytes: usize,
        path: &[ComponentFieldPathSegment],
    ) -> Result<(), ComponentShapeError> {
        self.add_node(depth, bytes)
            .map_err(|kind| shape_error(path, kind))
    }
}

pub(super) fn shape_error(
    path: &[ComponentFieldPathSegment],
    kind: ComponentShapeErrorKind,
) -> ComponentShapeError {
    ComponentShapeError {
        path: ComponentFieldPath::new(path.iter().cloned()),
        kind,
    }
}

/// Validated once before publication by derived value codecs.
#[doc(hidden)]
#[derive(Clone)]
pub struct ValidatedShape(ComponentValueShape);

impl ValidatedShape {
    pub fn new(shape: ComponentValueShape) -> Result<Self, ComponentCodecError> {
        shape.validate()?;
        Ok(Self(shape))
    }
    pub fn shape(&self) -> &ComponentValueShape {
        &self.0
    }
    pub fn validate_value(&self, value: ComponentValueRef<'_>) -> Result<(), ComponentShapeError> {
        self.0.validate_value_node(value, 0, &mut Vec::new())
    }
}

/// Metadata for decoding a record from cells supplied in member declaration order.
#[doc(hidden)]
pub struct ComponentRecordSchema {
    members: Vec<ComponentShapeMember>,
    validation: Result<(), ComponentShapeError>,
}

impl ComponentRecordSchema {
    pub fn new(members: Vec<ComponentShapeMember>) -> Self {
        let shape = ComponentValueShape::Record { members };
        let validation = shape.validate();
        let ComponentValueShape::Record { members } = shape else {
            unreachable!()
        };
        Self {
            members,
            validation,
        }
    }

    /// Check the cached shape and default bounds before traversing projected cells.
    pub fn validate(&self) -> Result<(), ComponentShapeError> {
        self.validation.clone()
    }

    pub fn members(&self) -> &[ComponentShapeMember] {
        &self.members
    }

    pub(crate) fn materialize<'a>(
        &self,
        cell: &impl Fn(usize) -> Option<ComponentValueRef<'a>>,
    ) -> ComponentValue {
        ComponentValue::map(
            self.members
                .iter()
                .enumerate()
                .filter_map(|(index, member)| {
                    cell(index).map(|value| (&member.name, value.to_owned()))
                }),
        )
    }

    /// Check the derived layout before reading any cells. Keep the borrowed values on the
    /// stack so validation and decoding see the same input even for a stateful callback.
    pub fn read_validated_cells<'a, const N: usize>(
        &self,
        field: &str,
        ids: &[&str; N],
        cell: impl Fn(usize) -> Option<ComponentValueRef<'a>>,
    ) -> Result<[Option<ComponentValueRef<'a>>; N], ComponentCodecError> {
        if self.members.len() != N
            || self.members.iter().zip(ids).any(|(member, &id)| {
                member.name != id || member.id.as_ref().map(ComponentFieldId::as_str) != Some(id)
            })
        {
            return Err(ComponentCodecError::invalid_field(
                field,
                "record members in declared field ID order",
            ));
        }
        let cells = std::array::from_fn(cell);
        self.validate_cells(&|index| cells[index])?;
        Ok(cells)
    }

    pub fn validate_cells<'a>(
        &self,
        cell: &impl Fn(usize) -> Option<ComponentValueRef<'a>>,
    ) -> Result<(), ComponentShapeError> {
        self.validate()?;
        validate_record_members(&self.members, |index, _| cell(index), 0, &[])?;
        if let Some(geometry) = record_geometry(&self.members) {
            geometry
                .validate_value((&self.materialize(cell)).into())
                .map_err(|kind| shape_error(&[], kind))?;
        }
        Ok(())
    }
}

impl ComponentValueShape {
    pub fn validate(&self) -> Result<(), ComponentShapeError> {
        self.validate_shape_node(0, &mut ShapeBudget::default(), &mut Vec::new())
    }

    fn validate_shape_node(
        &self,
        depth: usize,
        budget: &mut ShapeBudget,
        path: &mut Vec<ComponentFieldPathSegment>,
    ) -> Result<(), ComponentShapeError> {
        budget.observe(depth, 1, path)?;
        match self {
            Self::Scalar {
                kind,
                numeric_domain,
                numeric_interval,
            } => {
                if let Some(domain) = numeric_domain
                    && domain.value_kind() != *kind
                {
                    return Err(shape_error(
                        path,
                        ComponentShapeErrorKind::InvalidNumericDomain {
                            kind: *kind,
                            domain: *domain,
                        },
                    ));
                }
                if matches!(
                    kind,
                    ComponentValueKind::List
                        | ComponentValueKind::Map
                        | ComponentValueKind::AssetRef
                        | ComponentValueKind::EntityRef
                ) {
                    return Err(shape_error(
                        path,
                        ComponentShapeErrorKind::InvalidScalarKind(*kind),
                    ));
                }
                if let Some(interval) = numeric_interval {
                    interval
                        .validate(*kind, *numeric_domain)
                        .map_err(|kind| shape_error(path, kind))?;
                }
            }
            Self::Opaque { kind }
                if !matches!(kind, ComponentValueKind::List | ComponentValueKind::Map) =>
            {
                return Err(shape_error(
                    path,
                    ComponentShapeErrorKind::InvalidOpaqueKind(*kind),
                ));
            }
            Self::Record { members } => {
                let mut names = BTreeSet::new();
                let mut ids = BTreeSet::new();
                for member in members {
                    if let Some(geometry) = member.record_geometry
                        && !geometry.matches_shape(members)
                    {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::InvalidGeometryRecord,
                        ));
                    }
                    if member.name.is_empty()
                        || member.name.len() > ComponentFieldId::MAX_BYTES
                        || member.name.chars().any(char::is_control)
                    {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::InvalidRecordMember,
                        ));
                    }
                    if !names.insert(&member.name) {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::DuplicateRecordMember(member.name.clone()),
                        ));
                    }
                    budget
                        .add_bytes(member.name.len())
                        .map_err(|kind| shape_error(path, kind))?;
                    path.push(ComponentFieldPathSegment::field(&member.name));
                    if let Some(id) = &member.id {
                        id.validate().map_err(|_| {
                            shape_error(path, ComponentShapeErrorKind::InvalidMemberId(id.clone()))
                        })?;
                        if !ids.insert(id) {
                            return Err(shape_error(
                                path,
                                ComponentShapeErrorKind::DuplicateMemberId(id.clone()),
                            ));
                        }
                        budget
                            .add_bytes(id.as_str().len())
                            .map_err(|kind| shape_error(path, kind))?;
                    }
                    member.shape.validate_shape_node(depth + 1, budget, path)?;
                    if !valid_string_choices(&member.shape, &member.choices) {
                        return Err(shape_error(path, ComponentShapeErrorKind::InvalidChoices));
                    }
                    if let Some(default) = &member.default_value {
                        validate_value_tree(default, depth + 1, budget, path)?;
                        validate_member_value(member, default.into(), depth + 1, path)?;
                    }
                    for choice in &member.choices {
                        budget.observe(depth + 1, choice.len(), path)?;
                    }
                    path.pop();
                }
            }
            Self::Enum { variants } => {
                if variants.is_empty() {
                    return Err(shape_error(path, ComponentShapeErrorKind::EmptyEnum));
                }
                let mut names = BTreeSet::new();
                let mut discriminants = BTreeSet::new();
                for variant in variants {
                    if !crate::path::valid_variant_name(&variant.name) {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::InvalidVariantName(variant.name.clone()),
                        ));
                    }
                    path.push(ComponentFieldPathSegment::variant(&variant.name));
                    budget.observe(depth + 1, variant.name.len() + 2, path)?;
                    if !names.insert(&variant.name) {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::DuplicateVariantName(variant.name.clone()),
                        ));
                    }
                    if !discriminants.insert(variant.discriminant) {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::DuplicateDiscriminant(variant.discriminant),
                        ));
                    }
                    if let Some(payload) = &variant.payload {
                        payload.validate_shape_node(depth + 1, budget, path)?;
                    }
                    path.pop();
                }
            }
            Self::Set { item } => {
                if !SetItemKey::supports(item) {
                    return Err(shape_error(
                        path,
                        ComponentShapeErrorKind::InvalidSetItemShape,
                    ));
                }
                item.validate_shape_node(depth + 1, budget, path)?;
            }
            Self::Bitmask { bits, registry } => {
                validate_mask(*bits, 0).map_err(|kind| shape_error(path, kind))?;
                if let Some(registry) = registry {
                    validate_bitmask_registry_name(registry).map_err(|_| {
                        shape_error(
                            path,
                            ComponentShapeErrorKind::InvalidBitmaskRegistry(registry.clone()),
                        )
                    })?;
                    budget
                        .add_bytes(registry.len())
                        .map_err(|kind| shape_error(path, kind))?;
                }
            }
            Self::List { item } => item.validate_shape_node(depth + 1, budget, path)?,
            Self::KeyedList { item, key } => {
                key.validate().map_err(|_| {
                    shape_error(path, ComponentShapeErrorKind::InvalidListKey(key.clone()))
                })?;
                budget
                    .add_bytes(key.as_str().len())
                    .map_err(|kind| shape_error(path, kind))?;
                item.validate_shape_node(depth + 1, budget, path)?;
                keyed_list_member(item, key).map_err(|kind| shape_error(path, kind))?;
            }
            Self::Map { value } => value.validate_shape_node(depth + 1, budget, path)?,
            Self::Optional { value } => {
                if matches!(
                    value.as_ref(),
                    Self::Optional { .. }
                        | Self::Scalar {
                            kind: ComponentValueKind::Null,
                            ..
                        }
                ) {
                    return Err(shape_error(path, ComponentShapeErrorKind::InvalidOptional));
                }
                value.validate_shape_node(depth + 1, budget, path)?;
            }
            _ => {}
        }
        Ok(())
    }

    #[must_use]
    pub fn accepts_value<'a>(&self, value: impl Into<ComponentValueRef<'a>>) -> bool {
        self.validate_value(value).is_ok()
    }

    /// Checks the declared shape of a component value.
    pub fn validate_value<'a>(
        &self,
        value: impl Into<ComponentValueRef<'a>>,
    ) -> Result<(), ComponentShapeError> {
        self.validate_value_at(value.into(), 0)
    }

    /// Checks a value at its existing depth within a field, whose root has depth zero.
    pub fn validate_value_at(
        &self,
        value: ComponentValueRef<'_>,
        outer_depth: usize,
    ) -> Result<(), ComponentShapeError> {
        self.validate()?;
        self.validate_value_node(value, outer_depth, &mut Vec::new())
    }

    fn validate_value_node(
        &self,
        value: ComponentValueRef<'_>,
        absolute_depth: usize,
        path: &mut Vec<ComponentFieldPathSegment>,
    ) -> Result<(), ComponentShapeError> {
        let expected = self.value_kind();
        match (self, value.kind()) {
            (Self::Optional { .. }, ComponentValueKind::Null) => Ok(()),
            (Self::Optional { value: shape }, _) => {
                shape.validate_value_node(value, absolute_depth, path)
            }
            (
                Self::Scalar {
                    kind,
                    numeric_domain,
                    numeric_interval,
                },
                actual,
            ) if actual == *kind => {
                if let ComponentValue::PackedF32(values) = value.as_value()
                    && values.iter().any(|value| !value.is_finite())
                {
                    return Err(shape_error(
                        path,
                        ComponentShapeErrorKind::NonFinitePackedFloat,
                    ));
                }
                if let Some(domain) = numeric_domain
                    && !domain.accepts_value(value)
                {
                    return Err(shape_error(
                        path,
                        ComponentShapeErrorKind::NumericDomain(*domain),
                    ));
                }
                if let Some(interval) = numeric_interval
                    && !interval.accepts_value(value, *numeric_domain)
                {
                    return Err(shape_error(path, ComponentShapeErrorKind::NumericInterval));
                }
                Ok(())
            }
            (Self::EntityRef, ComponentValueKind::EntityRef) => Ok(()),
            (Self::StableAssetRef { .. }, ComponentValueKind::AssetRef) => Ok(()),
            (Self::AssetProductRef { .. }, _) if super::asset_product(value).is_some() => Ok(()),
            (Self::AssetRef { .. }, _) if crate::decode_asset_reference_value(value).is_ok() => {
                Ok(())
            }
            (Self::Opaque { kind }, actual) if actual == *kind => Ok(()),
            (Self::DynamicMap { .. }, ComponentValueKind::Map) => validate_value_tree(
                value.as_value(),
                absolute_depth,
                &mut ShapeBudget::default(),
                path,
            ),
            (Self::Record { members }, ComponentValueKind::Map) => {
                let values = value.as_map().expect("Map kind checked");
                let declared = members
                    .iter()
                    .map(|member| member.name.as_str())
                    .collect::<BTreeSet<_>>();
                validate_record_members(
                    members,
                    |_, member| values.get(&member.name),
                    absolute_depth,
                    path,
                )?;
                for name in values.keys() {
                    if !declared.contains(name) {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::UndeclaredMember(name.to_owned()),
                        ));
                    }
                }
                if let Some(geometry) = record_geometry(members) {
                    geometry
                        .validate_value(value)
                        .map_err(|kind| shape_error(path, kind))?;
                }
                Ok(())
            }
            (Self::Enum { variants }, ComponentValueKind::Map) => {
                let values = value.as_map().expect("Map kind checked");
                let (name, payload) = values
                    .iter()
                    .next()
                    .filter(|_| values.len() == 1)
                    .ok_or_else(|| {
                        shape_error(path, ComponentShapeErrorKind::ExpectedTaggedVariant)
                    })?;
                let variant = variants
                    .iter()
                    .find(|variant| variant.name == name)
                    .ok_or_else(|| {
                        shape_error(path, ComponentShapeErrorKind::UnknownVariant(name.into()))
                    })?;
                path.push(ComponentFieldPathSegment::variant(name));
                let unit = Self::scalar(ComponentValueKind::Null);
                variant
                    .payload
                    .as_ref()
                    .unwrap_or(&unit)
                    .validate_value_node(payload, absolute_depth + 1, path)?;
                path.pop();
                Ok(())
            }
            (Self::Set { item }, ComponentValueKind::List) => {
                let mut seen = BTreeSet::new();
                for (index, value) in value
                    .as_list()
                    .expect("List kind checked")
                    .iter()
                    .enumerate()
                {
                    push_index(path, index)?;
                    item.validate_value_node(value, absolute_depth + 1, path)?;
                    let key = SetItemKey::new(item, value).ok_or_else(|| {
                        shape_error(path, ComponentShapeErrorKind::InvalidSetItemShape)
                    })?;
                    if !seen.insert(key) {
                        return Err(shape_error(path, ComponentShapeErrorKind::DuplicateSetItem));
                    }
                    path.pop();
                }
                Ok(())
            }
            (Self::Bitmask { bits, .. }, ComponentValueKind::U64) => {
                validate_mask(*bits, value.as_u64().expect("U64 kind checked"))
                    .map_err(|kind| shape_error(path, kind))
            }
            (Self::List { item }, ComponentValueKind::List) => {
                let values = value.as_list().expect("List kind checked");
                for (index, value) in values.iter().enumerate() {
                    push_index(path, index)?;
                    item.validate_value_node(value, absolute_depth + 1, path)?;
                    path.pop();
                }
                Ok(())
            }
            (Self::KeyedList { item, key }, ComponentValueKind::List) => {
                let values = value.as_list().expect("List kind checked");
                let member =
                    keyed_list_member(item, key).map_err(|kind| shape_error(path, kind))?;
                let mut keys = HashSet::with_capacity(values.len());
                for (index, value) in values.iter().enumerate() {
                    push_index(path, index)?;
                    item.validate_value_node(value, absolute_depth + 1, path)?;
                    let key = value
                        .get(&member.name)
                        .and_then(ComponentPropertyKey::from_value)
                        .ok_or_else(|| {
                            shape_error(
                                path,
                                ComponentShapeErrorKind::MissingMember(member.name.clone()),
                            )
                        })?;
                    if !keys.insert(key.clone()) {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::DuplicateListKey(key),
                        ));
                    }
                    path.pop();
                }
                Ok(())
            }
            (Self::Map { value: shape }, ComponentValueKind::Map) => {
                for (name, value) in value.as_map().expect("Map kind checked").iter() {
                    path.push(ComponentFieldPathSegment::field(name));
                    shape.validate_value_node(value, absolute_depth + 1, path)?;
                    path.pop();
                }
                Ok(())
            }
            _ => Err(shape_error(
                path,
                ComponentShapeErrorKind::ValueKind {
                    expected,
                    actual: value.kind(),
                },
            )),
        }
    }
}

fn validate_record_members<'a>(
    members: &[ComponentShapeMember],
    cell: impl Fn(usize, &ComponentShapeMember) -> Option<ComponentValueRef<'a>>,
    absolute_depth: usize,
    path: &[ComponentFieldPathSegment],
) -> Result<(), ComponentShapeError> {
    let mut relative = Vec::new();
    for (index, member) in members.iter().enumerate() {
        let value = member.resolve_cell(cell(index, member)).ok_or_else(|| {
            shape_error(
                path,
                ComponentShapeErrorKind::MissingMember(member.name.clone()),
            )
        })?;
        validate_member_value(member, value, absolute_depth + 1, &mut relative).map_err(
            |error| ComponentShapeError {
                path: path
                    .iter()
                    .cloned()
                    .chain(std::iter::once(ComponentFieldPathSegment::field(
                        &member.name,
                    )))
                    .chain(error.path.into_segments())
                    .collect(),
                kind: error.kind,
            },
        )?;
    }
    Ok(())
}

fn validate_member_value(
    member: &ComponentShapeMember,
    value: ComponentValueRef<'_>,
    absolute_depth: usize,
    path: &mut Vec<ComponentFieldPathSegment>,
) -> Result<(), ComponentShapeError> {
    member
        .shape
        .validate_value_node(value, absolute_depth, path)?;
    if let Some(text) = value.as_str()
        && !member.choices.is_empty()
        && !member.choices.iter().any(|choice| choice == text)
    {
        return Err(shape_error(
            path,
            ComponentShapeErrorKind::UndeclaredChoice(text.into()),
        ));
    }
    Ok(())
}

pub(crate) fn record_geometry(members: &[ComponentShapeMember]) -> Option<GeometryRecord> {
    members.get(1).and_then(|member| member.record_geometry)
}

fn validate_value_tree(
    value: &ComponentValue,
    depth: usize,
    budget: &mut ShapeBudget,
    path: &mut Vec<ComponentFieldPathSegment>,
) -> Result<(), ComponentShapeError> {
    let bytes = match value {
        ComponentValue::Map(values) => return validate_map_node(values, depth, budget, path),
        ComponentValue::String(value) => value.len(),
        ComponentValue::AssetReference(_) | ComponentValue::EntityReference(_) => 16,
        ComponentValue::PackedU16(values) => std::mem::size_of_val(values.as_slice()),
        ComponentValue::PackedU32(values) => std::mem::size_of_val(values.as_slice()),
        ComponentValue::PackedI32(values) => std::mem::size_of_val(values.as_slice()),
        ComponentValue::PackedF32(values) => std::mem::size_of_val(values.as_slice()),
        ComponentValue::Bytes(values) => values.len(),
        _ => 8,
    };
    budget.observe(depth, bytes, path)?;
    match value {
        ComponentValue::List(values) => {
            for (index, value) in values.iter().enumerate() {
                push_index(path, index)?;
                validate_value_tree(value, depth + 1, budget, path)?;
                path.pop();
            }
        }
        ComponentValue::PackedF32(values) if values.iter().any(|value| !value.is_finite()) => {
            return Err(shape_error(
                path,
                ComponentShapeErrorKind::NonFinitePackedFloat,
            ));
        }
        _ => {}
    }
    Ok(())
}

fn validate_map_node(
    values: &BTreeMap<String, ComponentValue>,
    depth: usize,
    budget: &mut ShapeBudget,
    path: &mut Vec<ComponentFieldPathSegment>,
) -> Result<(), ComponentShapeError> {
    budget.observe(depth, 8, path)?;
    for (name, value) in values {
        budget
            .add_bytes(name.len())
            .map_err(|kind| shape_error(path, kind))?;
        path.push(ComponentFieldPathSegment::field(name));
        validate_value_tree(value, depth + 1, budget, path)?;
        path.pop();
    }
    Ok(())
}

pub(crate) fn validate_dynamic_map(
    values: &BTreeMap<String, ComponentValue>,
    depth: usize,
) -> Result<(), ComponentShapeError> {
    validate_map_node(values, depth, &mut ShapeBudget::default(), &mut Vec::new())
}

pub(crate) fn validate_component_shape_budget(
    schema: &ComponentSchema,
) -> Result<(), (ComponentFieldId, ComponentShapeError)> {
    let mut budget = ShapeBudget::default();
    for field in &schema.fields {
        validate_field_shape_budget(field, &mut budget)
            .map_err(|error| (field.id.clone(), error))?;
    }
    Ok(())
}

fn validate_field_shape_budget(
    field: &ComponentFieldSchema,
    budget: &mut ShapeBudget,
) -> Result<(), ComponentShapeError> {
    if field.path.segments().len() > MAX_SHAPE_DEPTH {
        return Err(shape_error(&[], ComponentShapeErrorKind::DepthLimit));
    }
    let path_bytes = field
        .path
        .segments()
        .iter()
        .fold(0_usize, |bytes, segment| {
            bytes.saturating_add(match segment {
                ComponentFieldPathSegment::Field(name)
                | ComponentFieldPathSegment::Variant(name) => name.len(),
                ComponentFieldPathSegment::Index(_) => 4,
                ComponentFieldPathSegment::Key(key) => match key {
                    ComponentPropertyKey::String(text) => text.len().saturating_add(4),
                    ComponentPropertyKey::I64(_) | ComponentPropertyKey::U64(_) => 8,
                },
            })
        });
    budget
        .add_bytes(path_bytes)
        .map_err(|kind| shape_error(&[], kind))?;
    let mut path = field.path.segments().to_vec();
    for tombstone in &field.member_tombstones {
        tombstone.validate().map_err(|error| {
            shape_error(&path, ComponentShapeErrorKind::InvalidMemberPath(error))
        })?;
        for (index, segment) in tombstone.segments().iter().enumerate() {
            let bytes = match segment {
                ComponentMemberPathSegment::Member(id)
                | ComponentMemberPathSegment::Variant(id) => id.as_str().len(),
                _ => 1,
            };
            budget.observe(index.saturating_add(1), bytes, &path)?;
        }
    }
    field
        .shape
        .validate_shape_node(path.len(), budget, &mut path)
}

pub(crate) fn validate_component_value_tree(
    value: &ComponentValue,
    depth: usize,
) -> Result<(), ComponentShapeError> {
    validate_value_tree(value, depth, &mut ShapeBudget::default(), &mut Vec::new())
}

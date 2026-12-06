use std::collections::{BTreeMap, BTreeSet};

use nara_asset::{AssetProductRef, AssetRef, StableAssetId};
use nara_core::{AssetId, EntityUuid};

use crate::{ComponentCodecError, ComponentValue, ComponentValueKind, ComponentValueRef};

use super::{ComponentShapeErrorKind, ComponentValueShape, validation::shape_error};

/// Adds and removes members of a reflected set. Removal takes precedence on overlap.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetPatch {
    pub add: Vec<ComponentValue>,
    pub remove: Vec<ComponentValue>,
}

impl SetPatch {
    pub fn apply(
        &self,
        current: &ComponentValue,
        shape: &ComponentValueShape,
    ) -> Result<ComponentValue, ComponentCodecError> {
        let ComponentValueShape::Set { item } = shape else {
            return Err(ComponentCodecError::invalid_field("<root>", "a set shape"));
        };
        shape.validate_value(current)?;
        let ComponentValue::List(current) = current else {
            unreachable!()
        };
        let entries = |values: &[ComponentValue]| {
            let mut entries = BTreeMap::new();
            for value in values {
                item.validate_value(value)?;
                let key = SetItemKey::new(item, value.into()).ok_or_else(|| {
                    shape_error(&[], ComponentShapeErrorKind::InvalidSetItemShape)
                })?;
                if entries.insert(key, value.clone()).is_some() {
                    return Err(shape_error(&[], ComponentShapeErrorKind::DuplicateSetItem));
                }
            }
            Ok(entries)
        };
        let mut result = entries(current)?;
        result.extend(entries(&self.add)?);
        for key in entries(&self.remove)?.into_keys() {
            result.remove(&key);
        }
        Ok(ComponentValue::List(result.into_values().collect()))
    }
}

/// Compares two sets by their declared item identity, independent of authored order.
/// Values that are equal structurally are accepted without rebuilding their keys.
pub fn same_set_members(
    item: &ComponentValueShape,
    left: &ComponentValue,
    right: &ComponentValue,
) -> bool {
    if left == right {
        return true;
    }
    let (ComponentValue::List(left), ComponentValue::List(right)) = (left, right) else {
        return false;
    };
    if left.len() != right.len() {
        return false;
    }
    let keys = |values: &[ComponentValue]| {
        values
            .iter()
            .map(|value| SetItemKey::new(item, value.into()))
            .collect::<Option<BTreeSet<_>>>()
    };
    keys(left).zip(keys(right)).is_some_and(|(a, b)| a == b)
}

/// Sets and clears bits. Clearing takes precedence on overlap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BitmaskPatch {
    pub set: u64,
    pub clear: u64,
}

impl BitmaskPatch {
    pub fn apply(&self, current: u64, bits: u8) -> Result<u64, ComponentCodecError> {
        for value in [current, self.set, self.clear] {
            validate_mask(bits, value).map_err(|kind| shape_error(&[], kind))?;
        }
        Ok((current | self.set) & !self.clear)
    }
}

pub(crate) fn validate_mask(bits: u8, value: u64) -> Result<(), ComponentShapeErrorKind> {
    if !(1..=64).contains(&bits) {
        return Err(ComponentShapeErrorKind::InvalidBitmaskWidth(bits));
    }
    if bits < 64 && value >> bits != 0 {
        return Err(ComponentShapeErrorKind::BitmaskOutOfRange { bits, value });
    }
    Ok(())
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SetItemKey {
    Bool(bool),
    I64(i64),
    U64(u64),
    String(String),
    Entity(EntityUuid),
    AssetPath(String),
    AssetId(StableAssetId),
    Product(AssetProductRef),
}

impl SetItemKey {
    pub(crate) fn new(shape: &ComponentValueShape, value: ComponentValueRef<'_>) -> Option<Self> {
        if matches!(shape, ComponentValueShape::AssetProductRef { .. }) {
            return asset_product(value).map(Self::Product);
        }
        if matches!(shape, ComponentValueShape::AssetRef { .. }) {
            return Some(match crate::decode_asset_reference_value(value).ok()? {
                AssetRef::Path(path) => Self::AssetPath(path.as_str().into()),
                AssetRef::StableId(id) => Self::AssetId(id),
                AssetRef::Product(product) => Self::Product(product),
            });
        }
        match value.as_value() {
            ComponentValue::Bool(value) => Some(Self::Bool(*value)),
            ComponentValue::I64(value) => Some(Self::I64(*value)),
            ComponentValue::U64(value) => Some(Self::U64(*value)),
            ComponentValue::String(value) => Some(Self::String(value.clone())),
            ComponentValue::EntityReference(value) => Some(Self::Entity(*value)),
            ComponentValue::AssetReference(value) => Some(Self::AssetId((*value).into())),
            _ => None,
        }
    }

    pub(super) fn supports(shape: &ComponentValueShape) -> bool {
        matches!(
            shape,
            ComponentValueShape::Scalar {
                kind: ComponentValueKind::String
                    | ComponentValueKind::I64
                    | ComponentValueKind::U64
                    | ComponentValueKind::Bool,
                ..
            } | ComponentValueShape::EntityRef
                | ComponentValueShape::AssetRef { .. }
                | ComponentValueShape::AssetProductRef { .. }
                | ComponentValueShape::StableAssetRef { .. }
                | ComponentValueShape::Bitmask { .. }
        )
    }
}

pub(crate) fn asset_product(value: ComponentValueRef<'_>) -> Option<AssetProductRef> {
    match crate::decode_asset_reference_value(value).ok()? {
        AssetRef::StableId(id) => AssetId::try_from(id).ok().map(AssetProductRef::primary),
        AssetRef::Product(product) => Some(product),
        AssetRef::Path(_) => None,
    }
}

/// Returns set items in native Postcard order using the declared item shape.
pub fn sort_set_items<'a>(
    item: &ComponentValueShape,
    values: &'a [ComponentValue],
) -> Result<Vec<&'a ComponentValue>, crate::ComponentShapeError> {
    let mut ordered = values
        .iter()
        .map(|value| {
            SetItemKey::new(item, value.into())
                .map(|key| (key, value))
                .ok_or_else(|| shape_error(&[], ComponentShapeErrorKind::InvalidSetItemShape))
        })
        .collect::<Result<Vec<_>, _>>()?;
    ordered.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    Ok(ordered.into_iter().map(|(_, value)| value).collect())
}

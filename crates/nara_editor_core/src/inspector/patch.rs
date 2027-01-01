use crate::value_draft::{self, unwrap_optional_shape};
use nara_reflect::{
    BitmaskPatch, ComponentCodecError, ComponentFieldSchema, ComponentValue, ComponentValueShape,
    KeyedListPatch, SetPatch,
};

/// An incremental edit evaluated against each target's current authored value.
#[derive(Debug, Clone)]
pub enum InspectorPatch {
    Bitmask(BitmaskPatch),
    Set(SetPatch),
    KeyedList(KeyedListPatch),
    ReplaceArray(ComponentValue),
}

pub(super) enum PatchShape<'a> {
    Bitmask(u8),
    Set(&'a ComponentValueShape),
    KeyedList(&'a ComponentValueShape),
    Array(&'a ComponentValueShape),
}

impl<'a> PatchShape<'a> {
    pub(super) fn of(shape: &'a ComponentValueShape) -> Option<Self> {
        use ComponentValueShape as Shape;
        match shape {
            Shape::Bitmask { bits, .. } => Some(Self::Bitmask(*bits)),
            Shape::Set { .. } => Some(Self::Set(shape)),
            _ if value_draft::array_text(shape) => Some(Self::Array(shape)),
            _ => match unwrap_optional_shape(shape) {
                inner @ Shape::KeyedList { .. } => Some(Self::KeyedList(inner)),
                _ => None,
            },
        }
    }

    pub(super) fn accepts(self, patch: &InspectorPatch) -> bool {
        match (self, patch) {
            (Self::Bitmask(_), InspectorPatch::Bitmask(_))
            | (Self::Set(_), InspectorPatch::Set(_))
            | (Self::KeyedList(_), InspectorPatch::KeyedList(_)) => true,
            (Self::Array(shape), InspectorPatch::ReplaceArray(value)) => shape.accepts_value(value),
            _ => false,
        }
    }
}

impl InspectorPatch {
    /// Evaluates the patch against a current value under the field's schema.
    pub fn apply(
        &self,
        current: &ComponentValue,
        field: &ComponentFieldSchema,
    ) -> Result<ComponentValue, ComponentCodecError> {
        match (self, PatchShape::of(field.shape()), current) {
            (Self::ReplaceArray(v), Some(PatchShape::Array(shape)), _) => {
                shape.validate_value(v)?;
                Ok(v.clone())
            }
            (Self::Bitmask(patch), Some(PatchShape::Bitmask(bits)), ComponentValue::U64(mask)) => {
                patch.apply(*mask, bits).map(ComponentValue::U64)
            }
            (Self::Set(patch), Some(PatchShape::Set(shape)), _) => patch.apply(current, shape),
            (Self::KeyedList(patch), Some(PatchShape::KeyedList(shape)), _) => {
                patch.validate_and_apply(current, shape).map_err(|error| {
                    ComponentCodecError::invalid_field(field.path().to_string(), error.to_string())
                })
            }
            _ => Err(ComponentCodecError::invalid_field(
                field.path().to_string(),
                "a value matching the patch shape",
            )),
        }
    }
}

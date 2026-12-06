use bevy_ecs::change_detection::{DetectChangesMut, Mut};
use nara_core::{Quat, Vec3};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentValueError,
};

use super::{KeyframeValue, MorphWeights3d, PropertyAnimationError, Transform3d};

#[derive(Clone, Copy)]
pub(in crate::animation) enum TransformField3d {
    Translation(Option<usize>),
    Rotation(Option<usize>),
    Scale(Option<usize>),
}

impl TransformField3d {
    pub(in crate::animation) fn parse(path: &ComponentFieldPath) -> Option<Self> {
        use ComponentFieldPathSegment::Field;
        let [Field(field), rest @ ..] = path.segments() else {
            return None;
        };
        let axis = match rest {
            [] => None,
            [Field(axis)] => Some(match axis.as_str() {
                "x" => 0,
                "y" => 1,
                "z" => 2,
                "w" if field == "rotation" => 3,
                _ => return None,
            }),
            _ => return None,
        };
        Some(match field.as_str() {
            "translation" => Self::Translation(axis),
            "rotation" => Self::Rotation(axis),
            "scale" => Self::Scale(axis),
            _ => return None,
        })
    }

    pub(super) fn read(
        self,
        transform: &Transform3d,
    ) -> Result<KeyframeValue, PropertyAnimationError> {
        use KeyframeValue as Value;
        let value = match self {
            Self::Translation(_) => Value::Vec3(transform.translation),
            Self::Rotation(_) => Value::Quat(transform.rotation),
            Self::Scale(_) => Value::Vec3(transform.scale),
        };
        check_finite(&value)?;
        Ok(match (self, value) {
            (Self::Translation(Some(axis)) | Self::Scale(Some(axis)), Value::Vec3(value)) => {
                Value::F32(value[axis])
            }
            (Self::Rotation(Some(axis)), Value::Quat(value)) => Value::F32(value.to_array()[axis]),
            (_, value) => value,
        })
    }

    pub(super) fn prepare(
        self,
        transform: &Transform3d,
        path: &ComponentFieldPath,
        value: &KeyframeValue,
    ) -> Result<TransformWrite3d, PropertyAnimationError> {
        use KeyframeValue as Value;
        check_finite(value)?;
        self.read(transform)?;
        Ok(match (self, value) {
            (Self::Translation(None), Value::Vec3(value)) => TransformWrite3d::Translation(*value),
            (Self::Rotation(None), Value::Quat(value)) => TransformWrite3d::Rotation(*value),
            (Self::Rotation(None), Value::Vec4(value)) => {
                TransformWrite3d::Rotation(Quat::from_array(value.to_array()))
            }
            (Self::Scale(None), Value::Vec3(value)) => TransformWrite3d::Scale(*value),
            (Self::Translation(Some(axis)), Value::F32(value)) => {
                TransformWrite3d::TranslationAxis(axis, *value)
            }
            (Self::Rotation(Some(axis)), Value::F32(value)) => {
                TransformWrite3d::RotationAxis(axis, *value)
            }
            (Self::Scale(Some(axis)), Value::F32(value)) => {
                TransformWrite3d::ScaleAxis(axis, *value)
            }
            _ => return Err(PropertyAnimationError::WrongValue(path.clone())),
        })
    }
}

pub(super) enum TransformWrite3d {
    Translation(Vec3),
    Rotation(Quat),
    Scale(Vec3),
    TranslationAxis(usize, f32),
    RotationAxis(usize, f32),
    ScaleAxis(usize, f32),
}

impl TransformWrite3d {
    pub(super) fn commit(self, transform: Mut<'_, Transform3d>) {
        match self {
            Self::Translation(value) => transform
                .map_unchanged(|transform| &mut transform.translation)
                .set_if_neq(value),
            Self::Rotation(value) => transform
                .map_unchanged(|transform| &mut transform.rotation)
                .set_if_neq(value),
            Self::Scale(value) => transform
                .map_unchanged(|transform| &mut transform.scale)
                .set_if_neq(value),
            Self::TranslationAxis(axis, value) => transform
                .map_unchanged(|transform| &mut transform.translation[axis])
                .set_if_neq(value),
            Self::RotationAxis(axis, value) => {
                let mut channels = transform.rotation.to_array();
                channels[axis] = value;
                transform
                    .map_unchanged(|transform| &mut transform.rotation)
                    .set_if_neq(Quat::from_array(channels))
            }
            Self::ScaleAxis(axis, value) => transform
                .map_unchanged(|transform| &mut transform.scale[axis])
                .set_if_neq(value),
        };
    }
}

pub(super) fn morph_weight_index(path: &ComponentFieldPath) -> Option<u32> {
    use ComponentFieldPathSegment::{Field, Index};
    match path.segments() {
        [Field(field), Index(index)] if field == "weights" => Some(*index),
        _ => None,
    }
}

pub(super) fn read_morph_weight(
    morph: &MorphWeights3d,
    index: u32,
    path: &ComponentFieldPath,
) -> Result<f32, PropertyAnimationError> {
    morph.weights.get(index as usize).copied().ok_or_else(|| {
        ComponentCodecError::FieldPath(ComponentFieldPathError::IndexOutOfBounds {
            path: path.clone(),
            index,
            len: morph.weights.len(),
        })
        .into()
    })
}

pub(super) fn prepare_morph_weight(
    morph: &MorphWeights3d,
    index: u32,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<f32, PropertyAnimationError> {
    check_finite(value)?;
    let KeyframeValue::F32(value) = value else {
        return Err(PropertyAnimationError::WrongValue(path.clone()));
    };
    read_morph_weight(morph, index, path)?;
    Ok(*value)
}

pub(super) fn check_finite(value: &KeyframeValue) -> Result<(), PropertyAnimationError> {
    value
        .is_finite()
        .then_some(())
        .ok_or_else(|| ComponentCodecError::Value(ComponentValueError::NonFiniteFloat).into())
}

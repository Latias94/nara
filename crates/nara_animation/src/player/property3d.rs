use nara_core::{Quat, Vec3};
use nara_ecs::{DetectChangesMut, Mut};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentValueError,
};

use nara_scene::spatial::{EulerRot, MorphWeights3d, RenderOrder2d, Transform};

use super::{KeyframeValue, PropertyAnimationError};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RotationFamily {
    Quaternion,
    Z,
    Euler,
}

#[derive(Clone, Copy)]
pub(crate) enum TransformField3d {
    Translation(Option<usize>),
    Rotation(Option<usize>),
    RotationZ,
    RotationEuler,
    Scale(Option<usize>),
}

impl TransformField3d {
    pub(crate) fn parse(path: &ComponentFieldPath) -> Option<Self> {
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
            "rotation_z" if axis.is_none() => Self::RotationZ,
            "rotation_euler" if axis.is_none() => Self::RotationEuler,
            _ => return None,
        })
    }

    pub(super) fn rotation_family(self) -> Option<RotationFamily> {
        match self {
            Self::Rotation(_) => Some(RotationFamily::Quaternion),
            Self::RotationZ => Some(RotationFamily::Z),
            Self::RotationEuler => Some(RotationFamily::Euler),
            _ => None,
        }
    }

    pub(super) fn read(
        self,
        transform: &Transform,
    ) -> Result<KeyframeValue, PropertyAnimationError> {
        use KeyframeValue as Value;
        let value = match self {
            Self::Translation(_) => Value::Vec3(transform.translation),
            Self::Rotation(_) => Value::Quat(transform.rotation),
            Self::Scale(_) => Value::Vec3(transform.scale),
            Self::RotationZ => Value::F32(transform.z_angle()),
            Self::RotationEuler => {
                let (x, y, z) = transform.orientation().to_euler(EulerRot::XYZ);
                Value::Vec3(Vec3::new(x, y, z))
            }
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
        transform: &Transform,
        path: &ComponentFieldPath,
        value: &KeyframeValue,
    ) -> Result<TransformWrite3d, PropertyAnimationError> {
        use KeyframeValue as Value;
        check_finite(value)?;
        if self.rotation_family().is_some() && !transform.rotation.is_finite() {
            check_finite(&Value::Quat(transform.rotation))?;
        }
        self.read(transform)?;
        Ok(match (self, value) {
            (Self::Translation(None), Value::Vec3(value)) => TransformWrite3d::Translation(*value),
            (Self::Rotation(None), Value::Quat(value)) => TransformWrite3d::Rotation(*value),
            (Self::Rotation(None), Value::Vec4(value)) => {
                TransformWrite3d::Rotation(Quat::from_array(value.to_array()))
            }
            (Self::RotationZ, Value::F32(value)) => {
                TransformWrite3d::Rotation(Quat::from_rotation_z(*value))
            }
            (Self::RotationEuler, Value::Vec3(value)) => TransformWrite3d::Rotation(
                Quat::from_euler(EulerRot::XYZ, value.x, value.y, value.z),
            ),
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
    pub(super) fn commit(self, transform: Mut<'_, Transform>) {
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

#[derive(Clone, Copy)]
pub(crate) enum OrderField {
    Layer,
    SubOrder,
    YSortOffset,
    SortGroup,
}

impl OrderField {
    pub(crate) fn parse(path: &ComponentFieldPath) -> Option<Self> {
        match path.segments() {
            [ComponentFieldPathSegment::Field(field)] => match field.as_str() {
                "layer" => Some(Self::Layer),
                "sub_order" => Some(Self::SubOrder),
                "y_sort_offset" => Some(Self::YSortOffset),
                "sort_group" => Some(Self::SortGroup),
                _ => None,
            },
            _ => None,
        }
    }

    pub(super) fn prepare(
        self,
        path: &ComponentFieldPath,
        value: &KeyframeValue,
    ) -> Result<OrderWrite, PropertyAnimationError> {
        use KeyframeValue as V;
        let wrong = || PropertyAnimationError::WrongValue(path.clone());
        check_finite(value)?;
        Ok(match (self, value) {
            (Self::Layer, V::I64(x)) => OrderWrite::Layer(i32::try_from(*x).map_err(|_| wrong())?),
            (Self::SubOrder, V::F32(x)) => OrderWrite::SubOrder(*x),
            (Self::YSortOffset, V::F32(x)) => OrderWrite::YSortOffset(Some(*x)),
            (Self::SortGroup, V::I64(x)) => {
                OrderWrite::SortGroup(Some(i32::try_from(*x).map_err(|_| wrong())?))
            }
            _ => return Err(wrong()),
        })
    }

    pub(crate) fn read(self, order: &RenderOrder2d) -> KeyframeValue {
        match self {
            Self::Layer => KeyframeValue::I64(i64::from(order.layer)),
            Self::SubOrder => KeyframeValue::F32(order.sub_order),
            Self::YSortOffset => KeyframeValue::F32(order.y_sort_offset.unwrap_or_default()),
            Self::SortGroup => KeyframeValue::I64(i64::from(order.sort_group.unwrap_or_default())),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum OrderWrite {
    Layer(i32),
    SubOrder(f32),
    YSortOffset(Option<f32>),
    SortGroup(Option<i32>),
}

impl OrderWrite {
    pub(super) fn commit(self, order: Mut<'_, RenderOrder2d>) {
        match self {
            Self::Layer(value) => order
                .map_unchanged(|order| &mut order.layer)
                .set_if_neq(value),
            Self::SubOrder(value) => order
                .map_unchanged(|order| &mut order.sub_order)
                .set_if_neq(value),
            Self::YSortOffset(value) => order
                .map_unchanged(|order| &mut order.y_sort_offset)
                .set_if_neq(value),
            Self::SortGroup(value) => order
                .map_unchanged(|order| &mut order.sort_group)
                .set_if_neq(value),
        };
    }
}

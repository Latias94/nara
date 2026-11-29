//! Math records declare members in their native Postcard order.

use nara_core::{
    Aabb3d, Affine3A, BoundingSphere, IVec3, Mat3, Mat4, Quat, Ray3d, UVec3, Vec2, Vec3, Vec4,
};

use crate::{
    ComponentCodecError, ComponentFloat, ComponentNumericBound, ComponentNumericDomain,
    ComponentNumericInterval, ComponentShapeErrorKind, ComponentShapeMember, ComponentValue,
    ComponentValueKind, ComponentValueRef, ComponentValueShape, schema::GeometryRecord,
};

use super::{PersistentFieldCodec, private::Sealed};

fn require_record(
    value: ComponentValueRef<'_>,
    field: &str,
    count: usize,
    expected: &str,
) -> Result<(), ComponentCodecError> {
    if value.as_map().is_some_and(|members| members.len() == count) {
        Ok(())
    } else {
        Err(ComponentCodecError::invalid_field(field, expected))
    }
}

fn decode_member<T: PersistentFieldCodec>(
    value: ComponentValueRef<'_>,
    field: &str,
    name: &str,
) -> Result<T, ComponentCodecError> {
    let member = value
        .get(name)
        .ok_or_else(|| ComponentCodecError::missing_field(format!("{field}.{name}")))?;
    T::decode(member, name).map_err(|error| match error {
        ComponentCodecError::MissingField { field: child } => {
            ComponentCodecError::missing_field(format!("{field}.{child}"))
        }
        ComponentCodecError::InvalidField {
            field: child,
            expected,
        } => ComponentCodecError::invalid_field(format!("{field}.{child}"), expected),
        error => error,
    })
}

macro_rules! math_record_codec {
    ($native:ty, $member:ty, $new:ident, $expected:literal; $($axis:ident),+) => {
        impl Sealed for $native {}

        impl PersistentFieldCodec for $native {
            const HAS_ASSET_REFERENCES: bool = false;

            fn value_shape() -> ComponentValueShape {
                ComponentValueShape::record([
                    $((stringify!($axis).to_owned(), <$member>::value_shape())),+
                ])
            }

            fn decode(
                value: ComponentValueRef<'_>,
                field: &str,
            ) -> Result<Self, ComponentCodecError> {
                let count = [$(stringify!($axis)),+].len();
                require_record(value, field, count, $expected)?;
                Ok(Self::$new($(decode_member::<$member>(value, field, stringify!($axis))?),+))
            }

            fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
                Ok(ComponentValue::map([$((stringify!($axis), self.$axis.encode()?)),+]))
            }
        }
    };
}

math_record_codec!(Vec2, f32, new, "a closed vector record"; x, y);
math_record_codec!(Vec3, f32, new, "a closed vector record"; x, y, z);
math_record_codec!(Vec4, f32, new, "a closed vector record"; x, y, z, w);
math_record_codec!(IVec3, i32, new, "a closed vector record"; x, y, z);
math_record_codec!(UVec3, u32, new, "a closed vector record"; x, y, z);
math_record_codec!(Quat, f32, from_xyzw, "a closed xyzw record"; x, y, z, w);
math_record_codec!(Mat3, Vec3, from_cols, "a closed matrix column record"; x_axis, y_axis, z_axis);
math_record_codec!(Mat4, Vec4, from_cols, "a closed matrix column record";
    x_axis, y_axis, z_axis, w_axis
);

impl GeometryRecord {
    fn members(self) -> [&'static str; 2] {
        match self {
            Self::Ray3d => ["origin", "direction"],
            Self::Aabb3d => ["min", "max"],
        }
    }

    fn value_shape(self) -> ComponentValueShape {
        let [first, last] = self
            .members()
            .map(|name| ComponentShapeMember::new(name, Vec3::value_shape()));
        ComponentValueShape::record_members([
            first,
            ComponentShapeMember {
                record_geometry: Some(self),
                ..last
            },
        ])
    }

    pub(crate) fn matches_shape(self, members: &[ComponentShapeMember]) -> bool {
        let [first, last] = members else { return false };
        first.record_geometry.is_none()
            && last.record_geometry == Some(self)
            && members
                .iter()
                .zip(self.members())
                .all(|(member, name)| member.name == name && is_vec3_shape(&member.shape))
    }

    pub(crate) fn validate_value(
        self,
        value: ComponentValueRef<'_>,
    ) -> Result<(), ComponentShapeErrorKind> {
        match self {
            Self::Ray3d => Ray3d::decode(value, "ray")
                .map(|_| ())
                .map_err(|_| ComponentShapeErrorKind::InvalidRayDirection),
            Self::Aabb3d => Aabb3d::decode(value, "bounds")
                .map(|_| ())
                .map_err(|_| ComponentShapeErrorKind::UnorderedAabbBounds),
        }
    }
}

fn is_vec3_shape(shape: &ComponentValueShape) -> bool {
    let ComponentValueShape::Record { members } = shape else {
        return false;
    };
    members.len() == 3
        && members.iter().zip(["x", "y", "z"]).all(|(member, axis)| {
            member.name == axis
                && matches!(
                    member.shape,
                    ComponentValueShape::Scalar {
                        kind: ComponentValueKind::F64,
                        numeric_domain: Some(ComponentNumericDomain::F32),
                        ..
                    }
                )
        })
}

impl Sealed for Affine3A {}

impl PersistentFieldCodec for Affine3A {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> ComponentValueShape {
        ComponentValueShape::record([
            ("linear".into(), Mat3::value_shape()),
            ("translation".into(), Vec3::value_shape()),
        ])
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        require_record(value, field, 2, "a closed affine record")?;
        Ok(Self::from_mat3_translation(
            decode_member(value, field, "linear")?,
            decode_member(value, field, "translation")?,
        ))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([
            ("linear", Mat3::from(self.matrix3).encode()?),
            ("translation", Vec3::from(self.translation).encode()?),
        ]))
    }
}

impl Sealed for Ray3d {}

impl PersistentFieldCodec for Ray3d {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> ComponentValueShape {
        GeometryRecord::Ray3d.value_shape()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        require_record(value, field, 2, "a closed ray record")?;
        Self::new(
            decode_member(value, field, "origin")?,
            decode_member(value, field, "direction")?,
        )
        .ok_or_else(|| ComponentCodecError::invalid_field(field, "a ray with nonzero direction"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([
            ("origin", self.origin().encode()?),
            ("direction", self.direction().encode()?),
        ]))
    }
}

impl Sealed for Aabb3d {}

impl PersistentFieldCodec for Aabb3d {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> ComponentValueShape {
        GeometryRecord::Aabb3d.value_shape()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        require_record(value, field, 2, "a closed bounding box record")?;
        Self::new(
            decode_member(value, field, "min")?,
            decode_member(value, field, "max")?,
        )
        .ok_or_else(|| ComponentCodecError::invalid_field(field, "ordered bounding box corners"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([
            ("min", self.min().encode()?),
            ("max", self.max().encode()?),
        ]))
    }
}

impl Sealed for BoundingSphere {}

impl PersistentFieldCodec for BoundingSphere {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> ComponentValueShape {
        let radius = f32::value_shape().with_numeric_interval(ComponentNumericInterval::F64 {
            min: Some(ComponentNumericBound::Included(
                ComponentFloat::new(0.0).expect("zero is finite"),
            )),
            max: None,
        });
        ComponentValueShape::record([
            ("center".into(), Vec3::value_shape()),
            ("radius".into(), radius),
        ])
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        require_record(value, field, 2, "a closed bounding sphere record")?;
        Self::new(
            decode_member(value, field, "center")?,
            decode_member(value, field, "radius")?,
        )
        .ok_or_else(|| ComponentCodecError::invalid_field(field, "a nonnegative sphere radius"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([
            ("center", self.center().encode()?),
            ("radius", self.radius().encode()?),
        ]))
    }
}
